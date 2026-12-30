//! 腾讯微云回收站：列表 / 恢复 / 彻底删除 / 清空。
//!
//! 已真机验证（2026-12）：
//! * 列表 `weiyunQdiskClient/DiskRecycleList`（cmd 2702）：`{start,count,sort_field,reverse_order,get_abstract_url}` →
//!   `{dir_list, file_list, total_dir_count, total_file_count, finish_flag}`；
//!   目录项：`{dir_key, dir_name, dir_dtime, dir_ttl, space, index_total, ...}`；
//!   文件项：`{file_id, filename, file_dtime, file_ttl, file_size, file_sha, ...}`；
//!   时间字段是**毫秒**；`dir_ttl`/`file_ttl` 是到期时间（毫秒，真机为删除后 +7 天）。
//! * 恢复 `DiskRecycleDirFileBatchRestore`（cmd 2708）：
//!   `{dst_ppdir_key, dst_pdir_key, dir_list:[{recycle_dir_key, recycle_dir_name, team_info:{}, batch_id}],
//!   file_list:[{recycle_file_id, recycle_filename, team_info:{}, batch_id}]}`；
//!   恢复到个人网盘根时 `dst_pdir_key=main_dir_key`、`dst_ppdir_key=root_dir_key`。
//! * 彻底删除/清空 `DiskRecycleDirFileClear`（cmd 2710）：
//!   `{dir_list:[{dir_key,dir_name}], file_list:[{file_id,filename}]}`；回执 `dir_list`/`file_list` 各带 `retcode`。
//!   真机验证：只清指定条目（不传空数组的全部清空）。
//! * 删除普通文件/目录（`DiskDirFileBatchDeleteEx`）默认进回收站，不直接彻底删除。

use crate::api::{ms_to_secs, vint, vstr};
use crate::files;
use crate::WeiyunDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RecycleEntry};
use wp_core::{Error, Result};

/// 回收站目录项 → `RecycleEntry`。
pub(crate) fn parse_recycle_dir(item: &Value) -> RecycleEntry {
    let name = vstr(item.get("dir_name"));
    RecycleEntry {
        id: vstr(item.get("dir_key")),
        name,
        path: String::new(),
        is_dir: true,
        size: 0,
        deleted_at: ms_to_secs(item.get("dir_dtime")),
        original_path: String::new(),
    }
}

/// 回收站文件项 → `RecycleEntry`。
pub(crate) fn parse_recycle_file(item: &Value) -> RecycleEntry {
    let name = vstr(item.get("filename"));
    RecycleEntry {
        id: vstr(item.get("file_id")),
        name,
        path: String::new(),
        is_dir: false,
        size: vint(item.get("file_size")).max(0) as u64,
        deleted_at: ms_to_secs(item.get("file_dtime")),
        original_path: String::new(),
    }
}

/// 拉取回收站原始条目（自动翻页）：`(dir_list, file_list)`。
pub(crate) async fn list_raw(drive: &WeiyunDrive) -> Result<(Vec<Value>, Vec<Value>)> {
    const PAGE: i64 = 100;
    let mut dirs: Vec<Value> = Vec::new();
    let mut files: Vec<Value> = Vec::new();
    let mut start: i64 = 0;
    for _ in 0..20 {
        let data = drive
            .api
            .post_cmd(
                "weiyunQdiskClient",
                "DiskRecycleList",
                crate::api::CMD_RECYCLE_LIST,
                json!({
                    "start": start,
                    "count": PAGE,
                    "sort_field": 2,
                    "reverse_order": false,
                    "get_abstract_url": true,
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

/// 回收站列表（目录在前、文件在后）。
pub(crate) async fn list(drive: &WeiyunDrive) -> Result<Vec<RecycleEntry>> {
    let (dirs, files) = list_raw(drive).await?;
    let mut out: Vec<RecycleEntry> = Vec::with_capacity(dirs.len() + files.len());
    for d in &dirs {
        let e = parse_recycle_dir(d);
        if !e.id.is_empty() || !e.name.is_empty() {
            out.push(e);
        }
    }
    for f in &files {
        let e = parse_recycle_file(f);
        if !e.id.is_empty() || !e.name.is_empty() {
            out.push(e);
        }
    }
    Ok(out)
}

/// 构造恢复请求体（恢复到个人网盘根 `/`）。
pub(crate) fn build_restore_data(
    root_key: &str,
    top_key: &str,
    dirs: &[Value],
    files: &[Value],
) -> Value {
    let bid = files::batch_id();
    let dir_list: Vec<Value> = dirs
        .iter()
        .map(|d| {
            json!({
                "recycle_dir_key": vstr(d.get("dir_key")),
                "recycle_dir_name": vstr(d.get("dir_name")),
                "team_info": {},
                "batch_id": bid,
            })
        })
        .collect();
    let file_list: Vec<Value> = files
        .iter()
        .map(|f| {
            json!({
                "recycle_file_id": vstr(f.get("file_id")),
                "recycle_filename": vstr(f.get("filename")),
                "team_info": {},
                "batch_id": bid,
            })
        })
        .collect();
    json!({
        "dst_ppdir_key": top_key,
        "dst_pdir_key": root_key,
        "dir_list": dir_list,
        "file_list": file_list,
    })
}

/// 构造彻底删除/清空请求体。
pub(crate) fn build_clear_data(dirs: &[Value], files: &[Value]) -> Value {
    let dir_list: Vec<Value> = dirs
        .iter()
        .map(|d| json!({"dir_key": vstr(d.get("dir_key")), "dir_name": vstr(d.get("dir_name"))}))
        .collect();
    let file_list: Vec<Value> = files
        .iter()
        .map(|f| json!({"file_id": vstr(f.get("file_id")), "filename": vstr(f.get("filename"))}))
        .collect();
    json!({"dir_list": dir_list, "file_list": file_list})
}

/// 把回执数组汇总成 `OpReport`：按 `expected` 的 id 查找对应项；`retcode==0`（或 `ret` 为 null）算成功。
///
/// `id_ptrs` 是回执里可能出现的 id 字段名，依次尝试（如恢复回执用 `recycle_file_id`/`file_id`）。
pub(crate) fn report_from_receipts(
    expected: &[(String, String)],
    data: &Value,
    id_ptrs: &[&str],
) -> OpReport {
    let mut receipts: Vec<(String, i64, String)> = Vec::new();
    for arr_key in ["dir_list", "file_list"] {
        if let Some(arr) = data.get(arr_key).and_then(Value::as_array) {
            for it in arr {
                let mut id = String::new();
                for p in id_ptrs {
                    let v = vstr(it.get(*p));
                    if !v.is_empty() {
                        id = v;
                        break;
                    }
                }
                let code = if it.get("retcode").is_some() {
                    vint(it.get("retcode"))
                } else if it.get("ret").is_some() {
                    vint(it.get("ret"))
                } else {
                    0
                };
                let mut name = String::new();
                for p in [
                    "restore_filename",
                    "recycle_dir_name",
                    "recycle_filename",
                    "dir_name",
                    "filename",
                ] {
                    let v = vstr(it.get(p));
                    if !v.is_empty() {
                        name = v;
                        break;
                    }
                }
                receipts.push((id, code, {
                    let m = vstr(it.get("retmsg"));
                    if m.is_empty() {
                        name
                    } else {
                        m
                    }
                }));
            }
        }
    }
    let mut report = OpReport::default();
    for (id, name) in expected {
        let hit = receipts
            .iter()
            .find(|(rid, _, _)| !rid.is_empty() && rid == id);
        match hit {
            Some((_, code, msg)) if *code == 0 => report.success(),
            Some((_, code, msg)) => {
                report.fail(format!("{}：{}", if name.is_empty() { id } else { name }, format_args!("{msg}（{code}）")))
            }
            // 回执里没出现：服务端常常只返回失败项，视为成功
            None => report.success(),
        }
    }
    report
}

/// 从回收站恢复（恢复到个人网盘根 `/`）。
pub(crate) async fn restore(drive: &WeiyunDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Err(Error::other("没有要恢复的回收站条目"));
    }
    let (root_key, top_key) = files::ensure_root(drive).await?;
    let (dirs, files) = list_raw(drive).await?;
    let mut want_dirs: Vec<Value> = Vec::new();
    let mut want_files: Vec<Value> = Vec::new();
    let mut expected: Vec<(String, String)> = Vec::new();
    let mut report = OpReport::default();
    for id in ids {
        if let Some(d) = dirs.iter().find(|d| vstr(d.get("dir_key")) == *id) {
            want_dirs.push(d.clone());
            expected.push((id.clone(), vstr(d.get("dir_name"))));
        } else if let Some(f) = files.iter().find(|f| vstr(f.get("file_id")) == *id) {
            want_files.push(f.clone());
            expected.push((id.clone(), vstr(f.get("filename"))));
        } else {
            report.fail(format!("{id}：回收站中不存在该条目"));
        }
    }
    if expected.is_empty() {
        return Ok(report);
    }
    let data = build_restore_data(&root_key, &top_key, &want_dirs, &want_files);
    let resp = drive
        .api
        .post_cmd(
            "weiyunQdiskClient",
            "DiskRecycleDirFileBatchRestore",
            crate::api::CMD_RECYCLE_RESTORE,
            data,
        )
        .await?;
    let mut r = report_from_receipts(
        &expected,
        &resp,
        &["recycle_dir_key", "recycle_file_id", "dir_key", "file_id"],
    );
    // 合并前面「找不到条目」的失败
    r.ok += report.ok;
    r.failed += report.failed;
    r.errors.extend(report.errors);
    drive.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(r)
}

/// 彻底删除指定回收站条目（不可恢复）。
pub(crate) async fn delete(drive: &WeiyunDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Err(Error::other("没有要彻底删除的回收站条目"));
    }
    let (dirs, files) = list_raw(drive).await?;
    let mut want_dirs: Vec<Value> = Vec::new();
    let mut want_files: Vec<Value> = Vec::new();
    let mut expected: Vec<(String, String)> = Vec::new();
    let mut report = OpReport::default();
    for id in ids {
        if let Some(d) = dirs.iter().find(|d| vstr(d.get("dir_key")) == *id) {
            want_dirs.push(d.clone());
            expected.push((id.clone(), vstr(d.get("dir_name"))));
        } else if let Some(f) = files.iter().find(|f| vstr(f.get("file_id")) == *id) {
            want_files.push(f.clone());
            expected.push((id.clone(), vstr(f.get("filename"))));
        } else {
            report.fail(format!("{id}：回收站中不存在该条目"));
        }
    }
    if expected.is_empty() {
        return Ok(report);
    }
    let data = build_clear_data(&want_dirs, &want_files);
    let resp = drive
        .api
        .post_cmd(
            "weiyunQdiskClient",
            "DiskRecycleDirFileClear",
            crate::api::CMD_RECYCLE_CLEAR,
            data,
        )
        .await?;
    let mut r = report_from_receipts(&expected, &resp, &["dir_key", "file_id"]);
    r.ok += report.ok;
    r.failed += report.failed;
    r.errors.extend(report.errors);
    Ok(r)
}

/// 清空回收站（**不可恢复**；会删除账号回收站里的全部条目，调用方需二次确认）。
pub(crate) async fn clear(drive: &WeiyunDrive) -> Result<OpReport> {
    let (dirs, files) = list_raw(drive).await?;
    if dirs.is_empty() && files.is_empty() {
        return Ok(OpReport::default());
    }
    let expected: Vec<(String, String)> = dirs
        .iter()
        .map(|d| (vstr(d.get("dir_key")), vstr(d.get("dir_name"))))
        .chain(files.iter().map(|f| (vstr(f.get("file_id")), vstr(f.get("filename")))))
        .collect();
    let data = build_clear_data(&dirs, &files);
    let resp = drive
        .api
        .post_cmd(
            "weiyunQdiskClient",
            "DiskRecycleDirFileClear",
            crate::api::CMD_RECYCLE_CLEAR,
            data,
        )
        .await?;
    Ok(report_from_receipts(&expected, &resp, &["dir_key", "file_id"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_recycle_file_real_shape() {
        // 真机回执样例（脱敏）
        let item = json!({
            "file_id": "19000000-0000-0000-0000-000000000001",
            "filename": "dbg.bin",
            "file_dtime": 1798650016000i64,
            "file_ttl": 1799254816000i64,
            "file_size": 212,
            "file_sha": "e743927f5d6f0452ca56a58659dc44492f7aed34",
            "ext_info": {"thumb_url": null}
        });
        let e = parse_recycle_file(&item);
        assert_eq!(e.id, "19000000-0000-0000-0000-000000000001");
        assert_eq!(e.name, "dbg.bin");
        assert!(!e.is_dir);
        assert_eq!(e.size, 212);
        assert_eq!(e.deleted_at, Some(1798650016));
        assert!(e.path.is_empty());
        assert!(e.original_path.is_empty());
    }

    #[test]
    fn parse_recycle_dir_real_shape() {
        let item = json!({
            "dir_key": "00000000000000000000000000000001",
            "dir_name": "sub2",
            "dir_dtime": 1798650040000i64,
            "dir_ttl": 1799254840000i64,
            "space": 1600037,
            "index_total": 2
        });
        let e = parse_recycle_dir(&item);
        assert_eq!(e.id, "00000000000000000000000000000001");
        assert_eq!(e.name, "sub2");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        assert_eq!(e.deleted_at, Some(1798650040));
    }

    #[test]
    fn parse_recycle_handles_empty_and_bad_time() {
        let e = parse_recycle_file(&json!({"file_id": "F", "filename": "n", "file_size": -1, "file_dtime": 0}));
        assert_eq!(e.size, 0);
        assert_eq!(e.deleted_at, None);
        let e = parse_recycle_dir(&json!({}));
        assert_eq!(e.id, "");
        assert!(e.is_dir);
    }

    #[test]
    fn build_restore_data_shape() {
        let dirs = vec![json!({"dir_key": "DK", "dir_name": "d"})];
        let files = vec![json!({"file_id": "FK", "filename": "f.txt"})];
        let d = build_restore_data("ROOT", "TOP", &dirs, &files);
        assert_eq!(d["dst_pdir_key"], "ROOT");
        assert_eq!(d["dst_ppdir_key"], "TOP");
        assert_eq!(d["dir_list"][0]["recycle_dir_key"], "DK");
        assert_eq!(d["dir_list"][0]["recycle_dir_name"], "d");
        assert_eq!(d["dir_list"][0]["team_info"], json!({}));
        assert!(d["dir_list"][0]["batch_id"].is_string());
        assert_eq!(d["file_list"][0]["recycle_file_id"], "FK");
        assert_eq!(d["file_list"][0]["recycle_filename"], "f.txt");
    }

    #[test]
    fn build_clear_data_shape() {
        let dirs = vec![json!({"dir_key": "DK", "dir_name": "d"})];
        let files = vec![json!({"file_id": "FK", "filename": "f.txt"})];
        let d = build_clear_data(&dirs, &files);
        assert_eq!(d["dir_list"][0]["dir_key"], "DK");
        assert_eq!(d["dir_list"][0]["dir_name"], "d");
        assert_eq!(d["file_list"][0]["file_id"], "FK");
        assert_eq!(d["file_list"][0]["filename"], "f.txt");
        // 清空构造里不带 recycle_ 前缀
        assert!(d["file_list"][0].get("recycle_file_id").is_none());
    }

    #[test]
    fn receipts_all_success() {
        let data = json!({
            "dir_list": [{"dir_key": "DK", "retcode": 0, "retmsg": "(0)成功"}],
            "file_list": [{"file_id": "FK", "retcode": 0, "retmsg": "(0)成功"}]
        });
        let expected = vec![("DK".to_string(), "d".to_string()), ("FK".to_string(), "f".to_string())];
        let r = report_from_receipts(&expected, &data, &["dir_key", "file_id"]);
        assert_eq!(r.ok, 2);
        assert_eq!(r.failed, 0);
        assert!(r.is_ok());
    }

    #[test]
    fn receipts_reports_failure() {
        let data = json!({
            "file_list": [{"file_id": "FK", "retcode": 1020, "retmsg": "(1020)文件不存在"}]
        });
        let expected = vec![("FK".to_string(), "f.txt".to_string())];
        let r = report_from_receipts(&expected, &data, &["file_id"]);
        assert_eq!(r.ok, 0);
        assert_eq!(r.failed, 1);
        assert!(r.errors[0].contains("f.txt"));
        assert!(r.errors[0].contains("1020"));
    }

    #[test]
    fn receipts_missing_item_counts_as_success() {
        // 服务端只回失败项时，未出现的按成功计
        let data = json!({"file_list": [{"file_id": "BAD", "retcode": 1, "retmsg": "x"}]});
        let expected = vec![
            ("OK1".to_string(), "a".to_string()),
            ("BAD".to_string(), "b".to_string()),
        ];
        let r = report_from_receipts(&expected, &data, &["file_id"]);
        assert_eq!(r.ok, 1);
        assert_eq!(r.failed, 1);
    }

    #[test]
    fn receipts_restore_aliases() {
        // 恢复回执的 id 字段是 recycle_file_id / recycle_dir_key
        let data = json!({
            "dir_list": [{"recycle_dir_key": "DK", "retcode": 0, "retmsg": "(0)成功"}],
            "file_list": [{"recycle_file_id": "FK", "restore_filename": "f.bin", "retcode": 0, "retmsg": "(0)成功"}]
        });
        let expected = vec![("DK".to_string(), "d".to_string()), ("FK".to_string(), "f.bin".to_string())];
        let r = report_from_receipts(
            &expected,
            &data,
            &["recycle_dir_key", "recycle_file_id", "dir_key", "file_id"],
        );
        assert_eq!(r.ok, 2);
        assert_eq!(r.failed, 0);
    }

    #[test]
    fn receipts_with_null_ret_is_success() {
        let data = json!({"dir_list": [], "file_list": [{"share_key": "x", "ret": null}]});
        let expected = vec![("x".to_string(), "s".to_string())];
        let r = report_from_receipts(&expected, &data, &["share_key"]);
        assert_eq!(r.ok, 1);
    }

    #[test]
    fn receipts_empty_response_all_ok() {
        let expected = vec![("A".to_string(), "a".to_string()), ("B".to_string(), "b".to_string())];
        let r = report_from_receipts(&expected, &json!({}), &["file_id"]);
        assert_eq!(r.ok, 2);
        assert_eq!(r.failed, 0);
    }
}
