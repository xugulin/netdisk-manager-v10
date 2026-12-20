//! 文件接口：分页列目录、路径解析（逐级列目录模拟）、建目录、删除。
//!
//! 光鸭没有“路径/树”接口，路径解析只能从根开始逐段 `get_file_list` 找目录
//! （协议 §4.8）；本模块把这层模拟收拢在 `resolve_*` 里，上传/分享/下载复用。
//!
//! 业务码 159 = 目录已存在，创建目录时传入白名单并复用返回的 `fileId`。

use serde_json::{json, Value};
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RemoteEntry};
use wp_core::util::{is_under, join_path, norm_path, parent_path};
use wp_core::{Error, Result};

use crate::{as_i64, data_or_self, GuangyaDrive, CLIENT_ID};

/// 普通列表每页大小（服务端可能更小，循环以 `hasMore`/短页为终止条件）。
const PAGE_SIZE: u32 = 50;
/// 防御性上限，避免服务端异常导致死循环。
const MAX_PAGES: u32 = 200;
/// 任务轮询默认超时（重命名/移动等较轻量的操作）。
pub(crate) const TASK_WAIT_TIMEOUT: Duration = Duration::from_secs(90);
/// 任务轮询长超时（复制/转存/回收站恢复等可能搬运大量数据的操作）。
pub(crate) const TASK_WAIT_TIMEOUT_LONG: Duration = Duration::from_secs(600);
/// 任务状态轮询间隔。
const TASK_POLL_INTERVAL: Duration = Duration::from_millis(800);

/// 列目录（自动翻页）。
pub(crate) async fn list(drive: &GuangyaDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let dir = resolve_dir(drive, path).await?;
    list_all(drive, &dir.id, &dir.path).await
}

/// 取单个条目信息。
pub(crate) async fn stat(drive: &GuangyaDrive, path: &str) -> Result<RemoteEntry> {
    resolve_entry(drive, path).await
}

/// 递归创建目录（已存在则复用，159 兼容）。
pub(crate) async fn ensure_dir(drive: &GuangyaDrive, path: &str) -> Result<RemoteEntry> {
    let path = norm_path(path);
    if path == "/" {
        return Ok(root_entry());
    }
    let mut parent_id = String::new();
    let mut current = String::from("/");
    let mut last = root_entry();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let children = list_all(drive, &parent_id, &current).await?;
        if let Some(found) = children.into_iter().find(|e| e.name == seg) {
            if !found.is_dir {
                return Err(Error::other(format!(
                    "路径 {} 已存在同名文件，无法创建目录",
                    join_path(&current, seg)
                )));
            }
            parent_id = found.id.clone();
            current = found.path.clone();
            last = found;
            continue;
        }
        let created = create_dir(drive, &parent_id, &current, seg).await?;
        parent_id = created.id.clone();
        current = created.path.clone();
        last = created;
    }
    Ok(last)
}

/// 批量删除（移入回收站）；逐项解析 ID，部分失败写入 OpReport。
pub(crate) async fn delete(drive: &GuangyaDrive, paths: &[String]) -> Result<OpReport> {
    let mut report = OpReport::default();
    let mut ids: Vec<String> = Vec::new();
    for path in paths {
        match resolve_entry(drive, path).await {
            Ok(e) => {
                if e.id.is_empty() && e.path == "/" {
                    report.fail("不能删除根目录");
                } else {
                    ids.push(e.id);
                }
            }
            Err(e) => report.fail(format!("{path}：{e}")),
        }
    }
    if ids.is_empty() {
        return Ok(report);
    }
    let body = json!({ "fileIds": ids, "clientId": CLIENT_ID });
    drive
        .api_post("/userres/v1/file/delete_file", body, &[])
        .await?;
    for _ in 0..ids.len() {
        report.success();
    }
    Ok(report)
}

/// 重命名：`POST /userres/v1/file/rename`，body `fileId` + `newName`。
pub(crate) async fn rename_entry(
    drive: &GuangyaDrive,
    path: &str,
    new_name: &str,
) -> Result<RemoteEntry> {
    let new_name = new_name.trim();
    if new_name.is_empty() || new_name.contains('/') {
        return Err(Error::other("名称不能为空或包含 /"));
    }
    let old = resolve_entry(drive, path).await?;
    if old.id.is_empty() || old.path == "/" {
        return Err(Error::other("根目录不能重命名"));
    }
    let body = json!({
        "fileId": old.id,
        "newName": new_name,
        "clientId": CLIENT_ID,
    });
    let value = drive.api_post("/userres/v1/file/rename", body, &[]).await?;
    wait_task_if_any(drive, &value, TASK_WAIT_TIMEOUT).await?;
    let parent = parent_path(&old.path);
    let mut out = old;
    out.name = new_name.to_string();
    out.path = join_path(&parent, new_name);
    Ok(out)
}

/// move/copy 的拦截判定（纯逻辑）：返回应拦截的原因，`None` 表示可以提交。
///
/// 自身与子孙目录对 move 和 copy 都拦截：
/// * 目标就是源自身（`e.id == dest.id`）；
/// * 源是目录且目标位于源之下（`is_under(e.path, dest.path)`）。
/// 根目录（或缺少 fileId 的条目）与“移动时已在目标目录”也会拦截。
pub(crate) fn move_copy_block_reason(
    e: &RemoteEntry,
    dest: &RemoteEntry,
    is_move: bool,
) -> Option<String> {
    if e.id.is_empty() || e.path == "/" {
        return Some("根目录不能移动/复制".to_string());
    }
    if e.id == dest.id || (e.is_dir && is_under(&e.path, &dest.path)) {
        return Some("不能移动/复制到自身或其子目录".to_string());
    }
    if is_move && e.path == dest.path {
        return Some("文件已在目标目录".to_string());
    }
    None
}

/// 移动/复制公共实现：`file/move_file` / `file/copy_file`。
pub(crate) async fn move_or_copy(
    drive: &GuangyaDrive,
    paths: &[String],
    dest_dir: &str,
    is_move: bool,
) -> Result<OpReport> {
    let mut report = OpReport::default();
    if paths.is_empty() {
        return Ok(report);
    }
    let dest = resolve_dir(drive, dest_dir).await?;
    let mut ids = Vec::new();
    for path in paths {
        match resolve_entry(drive, path).await {
            Ok(e) => {
                if let Some(reason) = move_copy_block_reason(&e, &dest, is_move) {
                    report.fail(format!("{path}：{reason}"));
                } else {
                    ids.push(e.id);
                }
            }
            Err(e) => report.fail(format!("{path}：{e}")),
        }
    }
    if ids.is_empty() {
        return Ok(report);
    }
    let path = if is_move {
        "/userres/v1/file/move_file"
    } else {
        "/userres/v1/file/copy_file"
    };
    let value = drive
        .api_post(path, json!({"fileIds": ids, "parentId": dest.id}), &[])
        .await?;
    let timeout = if is_move {
        TASK_WAIT_TIMEOUT
    } else {
        TASK_WAIT_TIMEOUT_LONG
    };
    wait_task_if_any(drive, &value, timeout).await?;
    for _ in 0..ids.len() {
        report.success();
    }
    Ok(report)
}

/// 搜索（只支持从根目录搜索；用 `page` 翻页）。
pub(crate) async fn search_entries(
    drive: &GuangyaDrive,
    keyword: &str,
) -> Result<Vec<RemoteEntry>> {
    let keyword = keyword.trim();
    if keyword.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut page = 0u32;
    loop {
        let value = drive
            .api_post(
                "/userres/v1/file/search_files",
                json!({"name": keyword, "page": page, "pageSize": 100}),
                &[],
            )
            .await?;
        let data = data_or_self(&value);
        let mut entries = search_entries_from_data(data);
        if entries.is_empty() {
            // 有些响应直接是数组（data 字段本身是数组，或顶层就是数组）。
            let arr = value
                .get("data")
                .and_then(Value::as_array)
                .or_else(|| data.as_array());
            if let Some(arr) = arr {
                entries = arr.iter().filter_map(entry_from_search_value).collect();
            }
        }
        let count = entries.len();
        out.extend(entries);
        let has_more = data.get("hasMore").and_then(Value::as_bool);
        if count == 0 || has_more == Some(false) || (has_more.is_none() && count < 100) {
            break;
        }
        page += 1;
        if page > 100 {
            break;
        }
    }
    Ok(out)
}

/// 单次任务状态查询的结果（纯逻辑，便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskPoll {
    Pending,
    Succeeded,
    Failed { code: i64, message: String },
}

/// 把 `get_task_status` 的 `data` 映射成轮询结果（纯逻辑）。
///
/// * `status == 2 && detail.code == 0` → 成功；
/// * `status >= 3` 或 `status == 2 && detail.code != 0` → 失败；
/// * 其它（含 status 缺失/0/1）→ 继续轮询。
pub(crate) fn task_poll_result(task_id: &str, data: &Value) -> TaskPoll {
    let status = data.get("status").and_then(as_i64).unwrap_or(0);
    let detail = data.get("detail");
    let detail_code = detail
        .and_then(|d| d.get("code"))
        .and_then(as_i64)
        .unwrap_or(0);
    if status == 2 && detail_code == 0 {
        return TaskPoll::Succeeded;
    }
    if status >= 3 || (status == 2 && detail_code != 0) {
        let msg = detail
            .and_then(|d| d.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let message = if msg.is_empty() {
            format!("光鸭任务 {task_id} 失败（status={status}，detail.code={detail_code}）")
        } else {
            format!("光鸭任务 {task_id} 失败：{msg}")
        };
        return TaskPoll::Failed {
            code: detail_code,
            message,
        };
    }
    TaskPoll::Pending
}

/// 轮询超时错误文案：明确提示任务可能仍在后台执行。
pub(crate) fn task_timeout_error(task_id: &str, timeout: Duration) -> Error {
    Error::server(
        0,
        format!(
            "光鸭任务 {task_id} 等待超时（{}s）：任务已提交但仍在后台执行，请稍后刷新确认",
            timeout.as_secs()
        ),
    )
}

/// 若响应带 taskId，则轮询 `get_info_by_task_id`（兼容 147=进行中）。
///
/// 鉴权错误立即上报；其它错误（网络抖动/临时服务端错误）记录日志后继续重试，
/// 直到成功、明确失败或 `timeout` 到期。
pub(crate) async fn wait_task_if_any(
    drive: &GuangyaDrive,
    value: &Value,
    timeout: Duration,
) -> Result<()> {
    let data = data_or_self(value);
    let task_id = first_str(data, &["taskId", "task_id"]).unwrap_or_default();
    if task_id.is_empty() {
        return Ok(());
    }
    let started = Instant::now();
    let mut poll_errors = 0u32;
    // task-30（借鉴光鸭批量助手）：固定 800ms 轮询在长任务上请求过多，改为 0.8→1.2→1.8→2.7→4s 退避
    // （封顶 4s；总超时不变）。任务结束/失败仍然立即返回。
    let mut poll_delay_ms: u64 = TASK_POLL_INTERVAL.as_millis() as u64;
    loop {
        match drive
            .api_post(
                "/userres/v1/get_task_status",
                json!({"taskId": task_id}),
                &[],
            )
            .await
        {
            Ok(v) => match task_poll_result(&task_id, data_or_self(&v)) {
                TaskPoll::Succeeded => return Ok(()),
                TaskPoll::Failed { code, message } => {
                    return Err(Error::server(code, message));
                }
                TaskPoll::Pending => {}
            },
            Err(e) if e.is_auth() => return Err(e),
            // 只有网络/限流/5xx 等瞬时错误才值得轮询重试；NotFound/业务错误立即返回，
            // 避免 4xx 白等满 600s。
            Err(e) if !e.retryable() => return Err(e),
            Err(e) => {
                poll_errors += 1;
                if poll_errors == 1 {
                    wp_core::log_warn!("光鸭", "查询任务 {task_id} 状态失败，将重试直到超时：{e}");
                } else {
                    wp_core::log_debug!(
                        "光鸭",
                        "查询任务 {task_id} 状态仍失败（第 {poll_errors} 次）：{e}"
                    );
                }
            }
        }
        if started.elapsed() >= timeout {
            return Err(task_timeout_error(&task_id, timeout));
        }
        tokio::time::sleep(Duration::from_millis(poll_delay_ms)).await;
        poll_delay_ms = next_task_poll_delay_ms(poll_delay_ms);
    }
}

/// 光鸭批量操作任务轮询退避：800 → 1200 → 1800 → 2700 → 4000ms 封顶。
fn next_task_poll_delay_ms(cur_ms: u64) -> u64 {
    ((cur_ms.saturating_mul(3) / 2).max(800)).min(4000)
}

/// 列某个 `parentId` 下所有页；`parent_path` 用于拼统一逻辑路径。
pub(crate) async fn list_all(
    drive: &GuangyaDrive,
    parent_id: &str,
    parent_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut page = 0u32;
    loop {
        let body = json!({
            "pageSize": PAGE_SIZE,
            "orderBy": 3,
            "sortType": 1,
            "parentId": parent_id,
            "page": page,
            "clientId": CLIENT_ID,
        });
        let value = drive
            .api_post("/userres/v1/file/get_file_list", body, &[])
            .await?;
        let data = data_or_self(&value);
        let page_entries = entries_from_data(data, parent_path);
        let count = page_entries.len();
        out.extend(page_entries);
        let has_more = data.get("hasMore").and_then(Value::as_bool);
        if count == 0 || has_more == Some(false) {
            break;
        }
        // 没有 hasMore 时按“短页即最后一页”判断；有 hasMore=true 则必须继续。
        if has_more.is_none() && count < PAGE_SIZE as usize {
            break;
        }
        page += 1;
        if page > MAX_PAGES {
            return Err(Error::server(0, "文件列表分页超过上限，已中止"));
        }
    }
    Ok(out)
}

/// 从 `data.list` 解析条目（纯逻辑，便于单测）。
pub(crate) fn entries_from_data(data: &Value, parent_path: &str) -> Vec<RemoteEntry> {
    data.get("list")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|v| entry_from_value(v, parent_path))
                .collect()
        })
        .unwrap_or_default()
}

/// 把一个文件列表条目映射成统一模型。
pub(crate) fn entry_from_value(v: &Value, parent_path: &str) -> Option<RemoteEntry> {
    let name = first_str(v, &["fileName", "name"])?;
    if name.trim().is_empty() {
        return None;
    }
    let id = first_str(v, &["fileId", "id", "file_id"]).unwrap_or_default();
    let res_type = as_i64(v.get("resType").unwrap_or(&Value::Null)).unwrap_or(0);
    let is_dir = res_type == 2;
    let size = if is_dir {
        0
    } else {
        first_u64(v, &["fileSize", "size", "fileSizeBytes"]).unwrap_or(0)
    };
    let modified = first_ts(v, &["updateTime", "utime", "modifyTime", "mtime", "ctime"]);
    let created = first_ts(v, &["ctime", "createTime", "createdAt"]);
    Some(RemoteEntry {
        id,
        name: name.clone(),
        path: join_path(parent_path, &name),
        is_dir,
        size,
        modified,
        created,
        thumbnail: thumbnail_from_value(v),
        raw: Some(v.clone()),
    })
}

/// 搜索结果条目的父目录是否明确为根目录（纯逻辑）。
///
/// 搜索结果可能来自任意层级，但响应里通常只带父目录 id/名，没有完整路径：
/// * `parentId` / `parentFileId` / `parent_id` 为空串、`null` 或 `0` → 根目录；
/// * 这些字段非空 → 嵌套目录；
/// * 缺少父 id 时退回到 `parentName` / `fullParentIds`：空 → 根，非空 → 嵌套；
/// * 都没有 → `None`（无法判断父目录，调用方 path 留空，不伪造 `/<name>`）。
pub(crate) fn search_parent_is_root(v: &Value) -> Option<bool> {
    for key in ["parentId", "parentFileId", "parent_id"] {
        let Some(val) = v.get(key) else { continue };
        return match val {
            Value::Null => Some(true),
            Value::String(s) => {
                let s = s.trim();
                Some(s.is_empty() || s == "/")
            }
            Value::Number(n) => Some(n.as_i64() == Some(0)),
            _ => None,
        };
    }
    // 光鸭搜索结果对根目录文件会省略 parentId 等字段，只带 depth=1；
    // depth>1 必为嵌套目录，depth=1 明确是根目录。
    if let Some(depth) = v.get("depth").and_then(as_i64) {
        return Some(depth <= 1);
    }
    for key in ["parentName", "parent_name"] {
        let Some(val) = v.get(key) else { continue };
        return match val {
            Value::Null => Some(true),
            Value::String(s) => {
                let s = s.trim();
                Some(s.is_empty() || s == "/")
            }
            _ => None,
        };
    }
    for key in ["fullParentIds", "full_parent_ids"] {
        let Some(val) = v.get(key) else { continue };
        return match val {
            Value::Null => Some(true),
            Value::Array(arr) => Some(arr.is_empty()),
            Value::String(s) => Some(s.trim().is_empty()),
            _ => None,
        };
    }
    None
}

/// 搜索结果条目映射（纯逻辑）。
///
/// 只有能确认父目录为根时才给出 `/<name>`；嵌套结果与无法判断父目录的结果
/// 一律把 `path` 留空——搜索响应通常不带完整路径，不能把所有结果都伪造成根目录。
pub(crate) fn entry_from_search_value(v: &Value) -> Option<RemoteEntry> {
    let mut entry = entry_from_value(v, "")?;
    entry.path = match search_parent_is_root(v) {
        Some(true) => join_path("/", &entry.name),
        _ => String::new(),
    };
    Some(entry)
}

/// 从搜索响应的 `data.list` 解析条目（纯逻辑）。
pub(crate) fn search_entries_from_data(data: &Value) -> Vec<RemoteEntry> {
    data.get("list")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(entry_from_search_value).collect())
        .unwrap_or_default()
}

/// 取条目里的缩略图 URL（HAR 确认字段名 `thumbnail`，见 Python
/// `文件接口.py:287-294`）。
///
/// 光鸭返回的 URL 里常出现**字面量** `\u0026`（反斜杠 + `u0026` 文本，不是 JSON
/// 转义），必须还原成 `&`，否则查询参数会整段粘在第一个 `\u0026` 后面。
/// 空串/纯空白视为没有缩略图（与 Python 源的真值判断一致）。
pub(crate) fn thumbnail_from_value(v: &Value) -> Option<String> {
    let raw = v.get("thumbnail").and_then(Value::as_str)?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(raw.replace("\\u0026", "&"))
}

/// 解析目录：返回带 `id` 的目录条目；根目录 id 为空串。
pub(crate) async fn resolve_dir(drive: &GuangyaDrive, path: &str) -> Result<RemoteEntry> {
    let path = norm_path(path);
    if path == "/" {
        return Ok(root_entry());
    }
    let mut parent_id = String::new();
    let mut current = root_entry();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let children = list_all(drive, &parent_id, &current.path).await?;
        let found = children
            .into_iter()
            .find(|e| e.name == seg && e.is_dir)
            .ok_or_else(|| Error::not_found(format!("目录不存在：{seg}")))?;
        parent_id = found.id.clone();
        current = found;
    }
    Ok(current)
}

/// 解析文件或目录。
pub(crate) async fn resolve_entry(drive: &GuangyaDrive, path: &str) -> Result<RemoteEntry> {
    let path = norm_path(path);
    if path == "/" {
        return Ok(root_entry());
    }
    let parent = parent_path(&path);
    let name = wp_core::util::base_name(&path);
    let dir = resolve_dir(drive, &parent).await?;
    let children = list_all(drive, &dir.id, &dir.path).await?;
    children
        .into_iter()
        .find(|e| e.name == name)
        .ok_or_else(|| Error::not_found(format!("文件不存在：{path}")))
}

/// 创建目录（159 = 已存在也放行，并复用其 fileId）。
pub(crate) async fn create_dir(
    drive: &GuangyaDrive,
    parent_id: &str,
    parent_path: &str,
    name: &str,
) -> Result<RemoteEntry> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::other("目录名不能为空"));
    }
    let body = json!({
        "parentId": parent_id,
        "dirName": name,
        "failIfNameExist": true,
    });
    // 159：目录已存在（云添加默认目录就依赖这个分支）。
    let value = drive
        .api_post("/userres/v1/file/create_dir", body, &[159])
        .await?;
    let data = data_or_self(&value);
    let id = first_str(data, &["fileId", "file_id"])
        .ok_or_else(|| Error::server(0, format!("创建目录响应缺少 fileId：{}", value)))?;
    let parent_path = norm_path(parent_path);
    let mut entry = entry_from_value(data, &parent_path)
        .unwrap_or_else(|| RemoteEntry::dir(name, join_path(&parent_path, name)));
    entry.id = id;
    entry.is_dir = true;
    entry.size = 0;
    if entry.name.trim().is_empty() {
        entry.name = name.to_string();
    }
    Ok(entry)
}

fn root_entry() -> RemoteEntry {
    RemoteEntry {
        id: String::new(),
        name: "/".into(),
        path: "/".into(),
        is_dir: true,
        ..Default::default()
    }
}

/// 取第一个非空字符串字段（数字也转成字符串）；供回收站/记录/云任务映射复用。
pub(crate) fn first_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        let Some(val) = v.get(*k) else { continue };
        let s = match val {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

/// 取第一个非负整数字段（数字/字符串都认）。
pub(crate) fn first_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    for k in keys {
        let Some(val) = v.get(*k) else { continue };
        if let Some(n) = val.as_u64() {
            return Some(n);
        }
        if let Some(n) = val.as_i64() {
            if n >= 0 {
                return Some(n as u64);
            }
        }
        if let Some(s) = val.as_str() {
            if let Ok(n) = s.trim().parse::<u64>() {
                return Some(n);
            }
        }
    }
    None
}

/// 服务端时间可能是秒、毫秒、浮点或字符串；统一成 Unix 秒。
pub(crate) fn first_ts(v: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        let Some(val) = v.get(*k) else { continue };
        let mut n = match val {
            Value::Number(n) => match n.as_f64() {
                Some(x) => x,
                None => continue,
            },
            Value::String(s) => match s.trim().parse::<f64>() {
                Ok(x) => x,
                Err(_) => continue,
            },
            _ => continue,
        };
        if !n.is_finite() || n <= 0.0 {
            continue;
        }
        if n > 1e12 {
            n /= 1000.0;
        }
        return Some(n as i64);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_mapping_file_and_dir() {
        let dir = json!({
            "fileId":"d1","fileName":"电影","resType":2,"fileSize":123,
            "ctime":1700000000,"utime":1700000100
        });
        let e = entry_from_value(&dir, "/").unwrap();
        assert!(e.is_dir);
        assert_eq!(e.id, "d1");
        assert_eq!(e.path, "/电影");
        assert_eq!(e.size, 0, "目录大小映射为 0");
        assert_eq!(e.modified, Some(1_700_000_100));
        assert_eq!(e.created, Some(1_700_000_000));

        let file = json!({
            "fileId":"f1","fileName":"a.mkv","resType":1,"fileSize":"12345",
            "utime":1700000000123i64
        });
        let e = entry_from_value(&file, "/电影").unwrap();
        assert!(!e.is_dir);
        assert_eq!(e.path, "/电影/a.mkv");
        assert_eq!(e.size, 12345, "字符串大小要能解析");
        assert_eq!(e.modified, Some(1_700_000_000), "毫秒要转秒");
        assert!(e.raw.is_some());
    }

    #[test]
    fn entry_mapping_thumbnail() {
        // HAR 里是字面量 \u0026（反斜杠 + u0026），要还原成 &。
        let v = json!({
            "fileId":"img1","fileName":"封面.jpg","resType":1,
            "thumbnail":"https://cdn.guangyapan.com/t/abc.jpg?x=1\\u0026y=2\\u0026z=3"
        });
        let e = entry_from_value(&v, "/相册").unwrap();
        assert_eq!(
            e.thumbnail.as_deref(),
            Some("https://cdn.guangyapan.com/t/abc.jpg?x=1&y=2&z=3")
        );

        // 没有字段 -> None
        let e = entry_from_value(&json!({"fileName":"a.txt","resType":1}), "/").unwrap();
        assert!(e.thumbnail.is_none());

        // 空串 / 纯空白 -> None
        for bad in ["", "   ", "\t\n"] {
            let e = entry_from_value(
                &json!({"fileName":"b.jpg","resType":1,"thumbnail":bad}),
                "/",
            )
            .unwrap();
            assert!(e.thumbnail.is_none(), "空缩略图 {bad:?} 应按无处理");
        }
    }

    #[test]
    fn entries_from_list_response() {
        let data = json!({
            "list": [
                {"fileId":"1","fileName":"a","resType":2},
                {"fileId":"2","fileName":"b.txt","resType":1,"fileSize":3},
                {"fileId":"3","resType":1},
                {"fileId":"4","fileName":"","resType":1}
            ]
        });
        let entries = entries_from_data(&data, "/");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a");
        assert_eq!(entries[1].size, 3);
        assert_eq!(entries_from_data(&json!({"list": null}), "/").len(), 0);
    }

    #[test]
    fn timestamp_normalization() {
        assert_eq!(
            first_ts(&json!({"ctime": 1700000000}), &["ctime"]),
            Some(1_700_000_000)
        );
        assert_eq!(
            first_ts(&json!({"ctime": "1700000000"}), &["ctime"]),
            Some(1_700_000_000)
        );
        assert_eq!(
            first_ts(&json!({"ctime": 1700000000123i64}), &["ctime"]),
            Some(1_700_000_000)
        );
        assert_eq!(first_ts(&json!({"ctime": 0}), &["ctime"]), None);
        assert_eq!(first_ts(&json!({}), &["ctime"]), None);
    }

    #[test]
    fn root_entry_shape() {
        let r = root_entry();
        assert_eq!(r.path, "/");
        assert_eq!(r.id, "");
        assert!(r.is_dir);
    }

    // ---- 新增纯逻辑 / 离线校验测试 ----

    #[test]
    fn entry_mapping_search_field_variants() {
        // 搜索接口字段变体：name / 数字 id / 字符串 resType / fileSizeBytes / mtime。
        let v = json!({
            "name": " 报告.pdf ",
            "id": 42,
            "resType": "1",
            "fileSizeBytes": "2048",
            "mtime": 1700000000,
        });
        let e = entry_from_value(&v, "/docs").unwrap();
        assert_eq!(e.id, "42");
        assert_eq!(e.name, "报告.pdf");
        assert_eq!(e.path, "/docs/报告.pdf");
        assert!(!e.is_dir);
        assert_eq!(e.size, 2048);
        assert_eq!(e.modified, Some(1_700_000_000));
        assert_eq!(e.created, None);

        // 缺少 id / resType 时走默认值，不 panic。
        let e = entry_from_value(&json!({"fileName": "a.txt"}), "/").unwrap();
        assert_eq!(e.id, "");
        assert!(!e.is_dir);
        assert_eq!(e.size, 0);
        assert_eq!(e.modified, None);
        assert_eq!(e.created, None);

        // 缺名 / 空白名不产出条目（映射后会被过滤掉）。
        assert!(entry_from_value(&json!({"fileId": "1", "resType": 1}), "/").is_none());
        assert!(entry_from_value(&json!({"fileName": "   ", "resType": 1}), "/").is_none());
    }

    #[test]
    fn search_response_mapping_from_wrapped_data() {
        // search_files 的响应形如 {"code":0,"data":{"list":[...],"hasMore":...}}。
        let value = json!({
            "code": 0,
            "msg": "success",
            "data": {
                "list": [
                    {"fileId":"s1","fileName":"流浪地球.mkv","resType":1,"fileSize":1024,"parentId":""},
                    {"fileId":"s2","fileName":"电影","resType":2,"fileSize":99,"parentId":""},
                    {"fileId":"s3","fileName":"嵌套.mkv","resType":1,"fileSize":10,"parentId":"dir-9"},
                    {"fileId":"s4","fileName":"未知父目录.mkv","resType":1,"fileSize":5}
                ],
                "hasMore": false,
                "total": 4
            }
        });
        let data = data_or_self(&value);
        let entries = search_entries_from_data(data);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].name, "流浪地球.mkv");
        assert_eq!(entries[0].path, "/流浪地球.mkv", "根目录条目给 /<name>");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[0].size, 1024);
        assert_eq!(entries[1].path, "/电影", "根目录目录条目同样给 /<name>");
        assert!(entries[1].is_dir);
        assert_eq!(entries[1].size, 0);
        assert_eq!(entries[2].path, "", "嵌套条目不能伪造成 /<name>");
        assert_eq!(entries[3].path, "", "无法判断父目录时 path 留空");
        assert_eq!(data.get("hasMore").and_then(Value::as_bool), Some(false));

        // 无结果 / 缺少 list：映射为空，搜索循环据此终止。
        assert!(search_entries_from_data(data_or_self(
            &json!({"code": 0, "data": {"list": [], "hasMore": false}})
        ))
        .is_empty());
        assert!(search_entries_from_data(data_or_self(&json!({"code": 0, "data": {}}))).is_empty());

        // data 直接是数组时，search_entries 的数组兜底分支逐项走 entry_from_search_value。
        let arr = json!([
            {"fileId":"a1","fileName":"a.mkv","resType":1,"parentId":""},
            {"fileId":"a2","fileName":"b","resType":2,"parentId":"p1"}
        ]);
        let mapped: Vec<RemoteEntry> = arr
            .as_array()
            .unwrap()
            .iter()
            .filter_map(entry_from_search_value)
            .collect();
        assert_eq!(mapped.len(), 2);
        assert_eq!(mapped[0].path, "/a.mkv");
        assert_eq!(mapped[1].path, "");
        assert!(mapped[1].is_dir);
    }

    #[test]
    fn search_parent_root_detection_and_mapping() {
        // parentId 空串 / null / 0 → 根目录。
        assert_eq!(search_parent_is_root(&json!({"parentId": ""})), Some(true));
        assert_eq!(
            search_parent_is_root(&json!({"parentId": null})),
            Some(true)
        );
        assert_eq!(search_parent_is_root(&json!({"parentId": 0})), Some(true));
        // 非空 parentId → 嵌套目录。
        assert_eq!(
            search_parent_is_root(&json!({"parentId": "d1"})),
            Some(false)
        );
        assert_eq!(
            search_parent_is_root(&json!({"parentFileId": "d1"})),
            Some(false)
        );
        assert_eq!(
            search_parent_is_root(&json!({"parent_id": "d1"})),
            Some(false)
        );
        // 缺少父 id 时退化到 parentName / fullParentIds。
        assert_eq!(
            search_parent_is_root(&json!({"parentName": ""})),
            Some(true)
        );
        assert_eq!(
            search_parent_is_root(&json!({"parentName": "电影"})),
            Some(false)
        );
        assert_eq!(
            search_parent_is_root(&json!({"fullParentIds": []})),
            Some(true)
        );
        assert_eq!(
            search_parent_is_root(&json!({"fullParentIds": ["d1"]})),
            Some(false)
        );
        // 实际线上响应：根目录条目省略 parentId，只带 depth=1；嵌套条目 depth>1。
        assert_eq!(
            search_parent_is_root(&json!({"fileName": "_敏感词测试_", "depth": 1})),
            Some(true)
        );
        assert_eq!(
            search_parent_is_root(&json!({"fileName": "测试", "depth": 2})),
            Some(false)
        );
        // 没有任何父字段 → 无法判断。
        assert_eq!(search_parent_is_root(&json!({"fileName": "x"})), None);

        let root = entry_from_search_value(
            &json!({"fileId":"1","fileName":"a.txt","resType":1,"parentId":""}),
        )
        .unwrap();
        assert_eq!(root.path, "/a.txt");
        let nested = entry_from_search_value(
            &json!({"fileId":"2","fileName":"b.txt","resType":1,"parentId":"d1"}),
        )
        .unwrap();
        assert_eq!(nested.path, "");
        let unknown =
            entry_from_search_value(&json!({"fileId":"3","fileName":"c.txt","resType":1})).unwrap();
        assert_eq!(unknown.path, "");
        // 标题里的 `/<name>` 不受父目录判断影响。
        assert_eq!(root.name, "a.txt");
    }

    #[test]
    fn search_full_page_mapping_covers_page_size_boundary() {
        // 搜索每页请求 pageSize=100；满页 100 条必须全部映射出来，不能丢条目，
        // 否则 hasMore 缺省时会被误判成短页而提前终止。
        let list: Vec<Value> = (0..100)
            .map(|i| {
                json!({
                    "fileId": format!("id-{i}"),
                    "fileName": format!("f{i}"),
                    "resType": 1,
                    "parentId": ""
                })
            })
            .collect();
        let value = json!({"code": 0, "data": {"list": list, "hasMore": true}});
        let data = data_or_self(&value);
        let entries = search_entries_from_data(data);
        assert_eq!(entries.len(), 100);
        assert_eq!(entries[0].name, "f0");
        assert_eq!(entries[99].id, "id-99");
        assert_eq!(entries[99].path, "/f99");
    }

    #[test]
    fn move_copy_blocks_self_and_descendant_for_both_operations() {
        let src_dir = RemoteEntry::dir("电影", "/电影").with_id("d1");
        let sub_dir = RemoteEntry::dir("合集", "/电影/合集").with_id("d2");
        let other_dir = RemoteEntry::dir("备份", "/备份").with_id("d3");
        let file = RemoteEntry::file("a.mkv", "/电影/a.mkv", 1).with_id("f1");
        let root = root_entry();

        for is_move in [true, false] {
            // 自身
            let reason = move_copy_block_reason(&src_dir, &src_dir, is_move).unwrap();
            assert!(
                reason.contains("自身或其子目录"),
                "is_move={is_move}, reason={reason}"
            );
            // 子孙目录
            let reason = move_copy_block_reason(&src_dir, &sub_dir, is_move).unwrap();
            assert!(
                reason.contains("自身或其子目录"),
                "is_move={is_move}, reason={reason}"
            );
            // 无关目录 / 文件不受目录子孙规则影响
            assert!(move_copy_block_reason(&src_dir, &other_dir, is_move).is_none());
            assert!(move_copy_block_reason(&file, &sub_dir, is_move).is_none());
            // 根目录拦截
            assert!(move_copy_block_reason(&root, &other_dir, is_move).is_some());
        }

        // id 相同即使路径不同也拦截（move/copy 都拦）。
        let same_id = RemoteEntry::dir("别名", "/另一个路径").with_id("d1");
        for is_move in [true, false] {
            let reason = move_copy_block_reason(&src_dir, &same_id, is_move).unwrap();
            assert!(reason.contains("自身或其子目录"));
        }

        // 源目录与目标路径相同但 id 不同：仅移动时按“已在目标目录”拦截。
        let same_path_other_id = RemoteEntry::dir("电影", "/电影").with_id("d9");
        assert_eq!(
            move_copy_block_reason(&src_dir, &same_path_other_id, true).as_deref(),
            Some("文件已在目标目录")
        );
        assert!(move_copy_block_reason(&src_dir, &same_path_other_id, false).is_none());
    }

    #[test]
    fn task_poll_status_mapping() {
        assert_eq!(
            task_poll_result("t1", &json!({})),
            TaskPoll::Pending,
            "缺少 status 继续轮询"
        );
        assert_eq!(
            task_poll_result("t1", &json!({"status": 1})),
            TaskPoll::Pending
        );
        assert_eq!(
            task_poll_result("t1", &json!({"status": 2})),
            TaskPoll::Succeeded
        );
        assert_eq!(
            task_poll_result("t1", &json!({"status": 2, "detail": {"code": 0}})),
            TaskPoll::Succeeded
        );
        assert_eq!(
            task_poll_result("t1", &json!({"status": "2"})),
            TaskPoll::Succeeded,
            "字符串 status 也认"
        );

        // status >= 3 均视为失败（不只是 3）。
        for status in [3, 4, 5] {
            match task_poll_result(
                "t1",
                &json!({"status": status, "detail": {"code": 7, "msg": "失败原因"}}),
            ) {
                TaskPoll::Failed { code, message } => {
                    assert_eq!(code, 7);
                    assert!(message.contains("光鸭任务 t1 失败"), "{message}");
                    assert!(message.contains("失败原因"), "{message}");
                }
                other => panic!("status={status} 应为失败：{other:?}"),
            }
        }
        // status == 2 但 detail.code != 0 也失败。
        match task_poll_result(
            "t1",
            &json!({"status": 2, "detail": {"code": 9, "msg": "校验失败"}}),
        ) {
            TaskPoll::Failed { code, message } => {
                assert_eq!(code, 9);
                assert!(message.contains("校验失败"), "{message}");
            }
            other => panic!("status=2 且 detail.code!=0 应为失败：{other:?}"),
        }
        // status >= 3 且没有 detail 文案时仍给出可读失败原因。
        match task_poll_result("t2", &json!({"status": 3})) {
            TaskPoll::Failed { code, message } => {
                assert_eq!(code, 0);
                assert!(message.contains("status=3"), "{message}");
            }
            other => panic!("status=3 应为失败：{other:?}"),
        }
    }

    #[test]
    fn task_timeout_error_mentions_background_execution() {
        let e = task_timeout_error("t-9", Duration::from_secs(600));
        let text = e.to_string();
        assert!(text.contains("600s"), "{text}");
        assert!(
            text.contains("任务已提交但仍在后台执行，请稍后刷新确认"),
            "{text}"
        );
    }

    #[test]
    fn first_str_prefers_key_order_and_skips_blanks() {
        let v = json!({"fileName": "  ", "name": " 第二个 ", "id": 12345});
        assert_eq!(
            first_str(&v, &["fileName", "name", "id"]),
            Some("第二个".to_string())
        );
        assert_eq!(
            first_str(&json!({"fileId": 98765}), &["fileId"]),
            Some("98765".to_string())
        );
        assert_eq!(
            first_str(
                &json!({"a": "", "b": "  ", "c": null, "d": true}),
                &["a", "b", "c", "d"]
            ),
            None
        );
        assert_eq!(first_str(&json!({}), &["missing"]), None);
    }

    #[test]
    fn first_u64_parses_strings_and_skips_negatives() {
        assert_eq!(first_u64(&json!({"a": " 123 "}), &["a"]), Some(123));
        assert_eq!(first_u64(&json!({"a": -5, "b": 7}), &["a", "b"]), Some(7));
        assert_eq!(
            first_u64(&json!({"a": "-1", "b": "abc"}), &["a", "b"]),
            None
        );
        assert_eq!(first_u64(&json!({"a": 0}), &["a"]), Some(0));
        assert_eq!(first_u64(&json!({}), &["a"]), None);
    }

    #[test]
    fn first_ts_units_and_threshold_boundaries() {
        assert_eq!(
            first_ts(&json!({"t": 1700000000}), &["t"]),
            Some(1_700_000_000)
        );
        assert_eq!(
            first_ts(&json!({"t": 1700000000123i64}), &["t"]),
            Some(1_700_000_000)
        );
        assert_eq!(
            first_ts(&json!({"t": "1700000000123"}), &["t"]),
            Some(1_700_000_000)
        );
        assert_eq!(
            first_ts(&json!({"t": 1700000000.9}), &["t"]),
            Some(1_700_000_000)
        );
        // 1e12 本身不缩放；只有大于 1e12 才按毫秒处理。
        assert_eq!(
            first_ts(&json!({"t": 1_000_000_000_000i64}), &["t"]),
            Some(1_000_000_000_000)
        );
        assert_eq!(
            first_ts(&json!({"t": 1_000_000_000_001i64}), &["t"]),
            Some(1_000_000_000)
        );
        // 0 / 负数 / 非数字被跳过，继续找下一个候选键。
        assert_eq!(
            first_ts(
                &json!({"a": 0, "b": -1, "c": "x", "d": 1700000000}),
                &["a", "b", "c", "d"]
            ),
            Some(1_700_000_000)
        );
        assert_eq!(first_ts(&json!({}), &["t"]), None);
    }

    #[test]
    fn thumbnail_non_string_and_raw_ampersand() {
        // 已经是裸 & 的 URL 保持原样。
        let v = json!({
            "fileName": "p.jpg",
            "resType": 1,
            "thumbnail": "https://cdn/a.jpg?x=1&y=2"
        });
        assert_eq!(
            entry_from_value(&v, "/").unwrap().thumbnail.as_deref(),
            Some("https://cdn/a.jpg?x=1&y=2")
        );

        // 字面量 \u0026 多处出现时全部还原，已有的裸 & 保持不变。
        assert_eq!(
            thumbnail_from_value(&json!({"thumbnail": "a?x=1\\u0026y=2&z=3\\u0026w=4"})).as_deref(),
            Some("a?x=1&y=2&z=3&w=4")
        );

        // 非字符串 / null → None。
        for bad in [json!(null), json!(123), json!({})] {
            let e = entry_from_value(&json!({"fileName": "p.jpg", "thumbnail": bad}), "/").unwrap();
            assert!(e.thumbnail.is_none());
        }
    }

    /// 离线测试驱动：仅用于不发起网络请求的提前返回/参数校验分支。
    /// 调用方一律用 `tokio::time::timeout` 包住；若分支误发请求，测试会失败。
    fn offline_drive() -> GuangyaDrive {
        let client = wp_net::client::build_client_default();
        GuangyaDrive {
            id: "guangya-test".into(),
            name: "光鸭测试".into(),
            device: crate::device::DeviceIdentity::default(),
            session: crate::session::SessionStore::load(std::env::temp_dir().join(format!(
                "wp-gy-test-no-session-{}-{}.json",
                std::process::id(),
                wp_core::util::random_hex(4)
            ))),
            api: client.clone(),
            xfer: client,
            qr: std::sync::Mutex::new(None),
            sms: std::sync::Mutex::new(None),
            verbose: false,
        }
    }

    /// move/copy 空路径列表直接返回空报告，不解析目标目录、不发请求。
    #[tokio::test]
    async fn move_or_copy_empty_paths_is_noop_without_network() {
        let drive = offline_drive();
        for is_move in [true, false] {
            let report = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                move_or_copy(&drive, &[], "/目标目录", is_move),
            )
            .await
            .expect("空路径列表不应发起网络请求")
            .unwrap();
            assert_eq!(report.ok, 0);
            assert_eq!(report.failed, 0);
            assert!(report.errors.is_empty());
        }
    }

    /// rename 的空名 / 含 `/` 名称在发起请求前就被拒绝。
    #[tokio::test]
    async fn rename_entry_rejects_invalid_name_before_network() {
        let drive = offline_drive();
        for bad in ["", "   ", "a/b", "  a/b  "] {
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                rename_entry(&drive, "/a.txt", bad),
            )
            .await
            .expect("非法名称应在请求前被拒绝")
            .unwrap_err();
            assert!(
                err.to_string().contains("名称不能为空或包含 /"),
                "bad={bad:?}, err={err}"
            );
        }
    }

    /// create_dir 的空目录名在发起请求前就被拒绝（不会进入 159 白名单分支）。
    #[tokio::test]
    async fn create_dir_rejects_blank_name_before_network() {
        let drive = offline_drive();
        for bad in ["", "   ", "\t\n"] {
            let err = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                create_dir(&drive, "", "/", bad),
            )
            .await
            .expect("空目录名应在请求前被拒绝")
            .unwrap_err();
            assert!(
                err.to_string().contains("目录名不能为空"),
                "bad={bad:?}, err={err}"
            );
        }
    }

    /// 搜索空关键词/纯空白直接返回空结果，不发起搜索请求。
    #[tokio::test]
    async fn search_entries_blank_keyword_is_empty_without_network() {
        let drive = offline_drive();
        for kw in ["", "   ", "\t\n"] {
            let entries = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                search_entries(&drive, kw),
            )
            .await
            .expect("空白关键词不应发起网络请求")
            .unwrap();
            assert!(entries.is_empty(), "关键词 {kw:?} 应返回空结果");
        }
    }

    /// 响应里没有 taskId/task_id（或为空）时，等待任务立即成功返回，不轮询。
    #[tokio::test]
    async fn wait_task_if_any_skips_when_no_task_id() {
        let drive = offline_drive();
        let values = [
            json!({}),
            json!({"code": 0, "data": {}}),
            json!({"code": 0, "data": {"taskId": ""}}),
            json!({"code": 0, "data": {"task_id": "   "}}),
            json!({"data": {"taskId": null}}),
        ];
        for value in values {
            let res = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                wait_task_if_any(&drive, &value, TASK_WAIT_TIMEOUT),
            )
            .await
            .unwrap_or_else(|_| panic!("无 taskId 不应发起轮询：{value}"));
            res.unwrap();
        }
    }

    #[test]
    fn task_poll_backoff_grows_and_caps_at_4s() {
        let mut d = 800u64;
        let mut seq = vec![d];
        for _ in 0..8 {
            d = next_task_poll_delay_ms(d);
            seq.push(d);
        }
        assert_eq!(&seq[..5], &[800, 1200, 1800, 2700, 4000]);
        assert_eq!(*seq.last().unwrap(), 4000);
    }
}
