//! 123云盘真实账号 E2E（默认 `#[ignore]`，需要真实登录态）。
//!
//! 运行方式：
//!
//! ```bash
//! # 方式 1：环境变量直接给登录文本（浏览器回传 JSON / authorToken+LoginUuid / Cookie 文本 / JWT）
//! PAN123_LOGIN='{"authorToken":"...","LoginUuid":"..."}' \
//!   cargo test -p wp-drive-pan123 --test real_account -- --ignored --nocapture
//!
//! # 方式 2：登录文本放文件（避免命令行泄漏）
//! PAN123_LOGIN_FILE=/tmp/pan123_login.json \
//!   cargo test -p wp-drive-pan123 --test real_account -- --ignored --nocapture
//! ```
//!
//! **安全纪律**：
//! * 只操作根目录下 `pan123_e2e_<随机>` 前缀的临时目录与同名分享；
//! * 绝不删除/清空用户真实文件、绝不清空回收站其它条目（只删自己前缀的条目）；
//! * 无论测试成败，结束时都清理自己创建的测试数据（失败也走 cleanup）；
//! * 不打印 token / 手机号 / 分享链接等敏感信息（日志只打大小、状态、前缀）。
//!
//! 真机结论（2026-12-30，见 `docs/123云盘适配器.md`）：
//! * 本次测试账号**无回收站权益**，删除即永久清理，`recycle_list` 为空；
//! * 搜索是**索引**（`SearchData`），刚上传的文件可能有数秒延迟 → 测试里对搜索做重试；
//! * 搜索按 `parentFileId` 限定范围且**递归**包含子目录。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use wp_core::model::{DownloadOptions, ShareInfo, UploadOptions};
use wp_core::DriveKind;
use wp_drive::{Drive, DriveInit, ShareOptions};
use wp_drive_pan123::create;

/// 失败时提前返回 `Err`（保证 cleanup 一定执行）。
macro_rules! chk {
    ($cond:expr, $($arg:tt)*) => {
        if !($cond) {
            return Err(format!($($arg)*));
        }
    };
}

macro_rules! chk_eq {
    ($a:expr, $b:expr, $($arg:tt)*) => {
        if ($a) != ($b) {
            return Err(format!("{}（实际 {:?} != 期望 {:?}）", format!($($arg)*), $a, $b));
        }
    };
}

static SEQ: AtomicU64 = AtomicU64::new(0);

fn rand_hex(n: usize) -> String {
    let mut s = String::new();
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678)
        ^ (std::process::id() as u64)
        ^ (SEQ.fetch_add(1, Ordering::Relaxed) << 17);
    const HEX: &[u8] = b"0123456789abcdef";
    for _ in 0..n {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        s.push(HEX[(state & 0xf) as usize] as char);
    }
    s
}

fn login_text() -> String {
    if let Ok(v) = std::env::var("PAN123_LOGIN") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    if let Ok(path) = std::env::var("PAN123_LOGIN_FILE") {
        match std::fs::read_to_string(&path) {
            Ok(s) if !s.trim().is_empty() => return s,
            Ok(_) => panic!("PAN123_LOGIN_FILE 为空：{path}"),
            Err(e) => panic!("读取 PAN123_LOGIN_FILE 失败（{path}）：{e}"),
        }
    }
    panic!("缺少登录态：请设置 PAN123_LOGIN 或 PAN123_LOGIN_FILE（authorToken/LoginUuid 或浏览器回传 JSON）");
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "pan123_e2e_{tag}_{}_{}",
        std::process::id(),
        rand_hex(6)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn progress_noop() -> wp_core::model::ProgressFn {
    Box::new(|_done, _total| true)
}

/// 清理自己前缀的数据：根目录同名目录 + 同名分享 + 回收站里自己前缀的条目。
async fn cleanup(drive: &std::sync::Arc<dyn Drive>, prefix: &str, share_ids: &[String]) {
    // 1) 取消本次创建的分享（按 id）
    if !share_ids.is_empty() {
        match drive.cancel_shares(share_ids).await {
            Ok(r) => println!("[cleanup] 取消分享：{}", r.summary()),
            Err(e) => println!("[cleanup] 取消分享失败（忽略）：{e}"),
        }
    }
    // 2) 取消名字带前缀的残留分享（只动自己的）
    if let Ok(shares) = drive.list_shares().await {
        let ids: Vec<String> = shares
            .iter()
            .filter(|s| s.title.starts_with(prefix) && !s.share_id.is_empty())
            .map(|s| s.share_id.clone())
            .collect();
        if !ids.is_empty() {
            let _ = drive.cancel_shares(&ids).await;
        }
    }
    // 3) 根目录下自己的临时目录（按名字前缀，绝不碰其他条目）
    if let Ok(entries) = drive.list("/").await {
        let paths: Vec<String> = entries
            .iter()
            .filter(|e| e.name.starts_with(prefix))
            .map(|e| e.path.clone())
            .collect();
        if !paths.is_empty() {
            match drive.delete(&paths).await {
                Ok(r) => println!("[cleanup] 删除临时目录：{}", r.summary()),
                Err(e) => println!("[cleanup] 删除临时目录失败（忽略）：{e}"),
            }
        }
    }
    // 4) 回收站里自己前缀的条目（无回收站权益的账号为空；只删自己前缀）
    if let Ok(list) = drive.recycle_list().await {
        let ids: Vec<String> = list
            .iter()
            .filter(|r| r.name.starts_with(prefix))
            .map(|r| r.id.clone())
            .collect();
        if !ids.is_empty() {
            match drive.recycle_delete(&ids).await {
                Ok(r) => println!("[cleanup] 彻底删除回收站测试数据：{}", r.summary()),
                Err(e) => println!("[cleanup] 彻底删除回收站测试数据失败（忽略）：{e}"),
            }
        }
    }
}

pub struct CleanupGuard {
    drive: std::sync::Arc<dyn Drive>,
    prefix: String,
    share_ids: Vec<String>,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        // Drop 里不能 await：用单独 runtime 阻塞执行 cleanup（失败也继续）。
        let drive = self.drive.clone();
        let prefix = self.prefix.clone();
        let share_ids = self.share_ids.clone();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(rt) = rt {
                rt.block_on(cleanup(&drive, &prefix, &share_ids));
            }
        });
        let _ = handle.join();
    }
}

#[tokio::test]
#[ignore]
async fn real_account_e2e() {
    let data_dir = temp_dir("data");
    let local_dir = temp_dir("local");
    let drive = create(DriveInit {
        id: "pan123_e2e".into(),
        name: "123云盘 E2E".into(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: true,
    })
    .expect("创建适配器失败");
    assert_eq!(drive.kind(), DriveKind::Pan123, "kind 应为 Pan123");

    let prefix = format!("pan123_e2e_{}", rand_hex(6));
    println!("[E2E] 测试前缀：{prefix}");

    // 兜底清理：即使 run_flow panic 也会在 Drop 时清理自己前缀的数据。
    let mut guard = CleanupGuard {
        drive: drive.clone(),
        prefix: prefix.clone(),
        share_ids: Vec::new(),
    };

    let outcome: Result<(), String> = run_flow(&drive, &prefix, &local_dir, &mut guard).await;

    // 正常路径：先显式清理，再 disarm（Drop 里不再重复清理）。
    cleanup(&drive, &prefix, &guard.share_ids).await;
    guard.share_ids.clear();
    std::mem::forget(guard);

    // 清理本地临时目录（本地数据，不含用户文件）
    let _ = std::fs::remove_dir_all(&local_dir);
    let _ = std::fs::remove_dir_all(&data_dir);

    match outcome {
        Ok(()) => println!("\n[E2E] ✅ 全部通过（前缀 {prefix} 已清理）"),
        Err(e) => panic!("\n[E2E] ❌ 失败：{e}"),
    }
}

async fn run_flow(
    drive: &std::sync::Arc<dyn Drive>,
    prefix: &str,
    local_dir: &std::path::Path,
    guard: &mut CleanupGuard,
) -> Result<(), String> {
    // ───── 1. 登录 + 账号信息 ─────
    let acc = drive
        .login_cookie(&login_text())
        .await
        .map_err(|e| format!("login_cookie：{e}"))?;
    println!(
        "[E2E] 账号：user_id={} display_name={} vip={:?}",
        acc.user_id, acc.display_name, acc.vip
    );
    chk!(!acc.user_id.is_empty(), "user/info 未返回 UID");
    let q = acc.quota.clone().ok_or("user/info 未返回容量")?;
    chk!(q.total > 0, "总容量应 > 0");
    chk!(q.used <= q.total, "已用容量不应超过总容量");
    println!(
        "[E2E] 容量：used={} total={} free={}（MB/GB 换算由 wp-core 提供）",
        q.used, q.total, q.free
    );

    // ───── 2. 根目录列表 ─────
    let root = drive.list("/").await.map_err(|e| format!("list /：{e}"))?;
    println!("[E2E] 根目录条目数：{}", root.len());
    chk!(root.iter().all(|e| e.path.starts_with('/')), "条目路径应以 / 开头");

    // ───── 3. 递归建目录 ─────
    let dir_path = format!("/{prefix}/sub");
    let created = drive
        .ensure_dir(&dir_path)
        .await
        .map_err(|e| format!("ensure_dir {dir_path}：{e}"))?;
    chk!(created.is_dir, "ensure_dir 应返回目录条目");
    chk_eq!(created.path, dir_path, "ensure_dir 路径");
    let again = drive
        .ensure_dir(&dir_path)
        .await
        .map_err(|e| format!("ensure_dir 幂等：{e}"))?;
    chk_eq!(again.id, created.id, "重复 ensure_dir 应复用同一目录");
    println!("[E2E] 已建目录 {dir_path}（id={}）", created.id);

    // ───── 4. 上传小文件（含覆盖同名）─────
    let name = "e2e_small.txt";
    let content1 = format!("pan123 e2e small file {}\n", rand_hex(16)).into_bytes();
    let local = local_dir.join(name);
    std::fs::write(&local, &content1).map_err(|e| format!("写本地文件：{e}"))?;
    let uploaded = drive
        .upload(&local, &format!("/{prefix}"), &UploadOptions::default(), progress_noop())
        .await
        .map_err(|e| format!("upload 小文件：{e}"))?;
    chk_eq!(uploaded.name, name, "上传文件名");
    chk_eq!(uploaded.size, content1.len() as u64, "上传文件大小");
    chk!(!uploaded.is_dir, "上传条目应为文件");
    chk!(!uploaded.id.is_empty(), "上传条目应有 id");
    println!("[E2E] 上传小文件成功：id={} size={}", uploaded.id, uploaded.size);

    // 覆盖同名：内容不同，重新上传后应为新内容
    let content2 = format!("pan123 e2e overwritten {}\n", rand_hex(16)).into_bytes();
    std::fs::write(&local, &content2).map_err(|e| format!("写本地文件：{e}"))?;
    let uploaded2 = drive
        .upload(&local, &format!("/{prefix}"), &UploadOptions::default(), progress_noop())
        .await
        .map_err(|e| format!("upload 覆盖：{e}"))?;
    chk_eq!(uploaded2.name, name, "覆盖上传文件名");
    chk_eq!(uploaded2.size, content2.len() as u64, "覆盖上传文件大小");

    // ───── 5. 列表 / stat / 路径解析 ─────
    let entries = drive
        .list(&format!("/{prefix}"))
        .await
        .map_err(|e| format!("list /{prefix}：{e}"))?;
    let found = entries
        .iter()
        .find(|e| e.name == name)
        .ok_or("列表未找到刚上传的文件")?;
    chk_eq!(found.size, content2.len() as u64, "列表文件大小");
    let st = drive
        .stat(&format!("/{prefix}/{name}"))
        .await
        .map_err(|e| format!("stat：{e}"))?;
    chk_eq!(st.id, found.id, "stat id 与列表一致");
    chk!(!st.is_dir, "stat 应为文件");
    println!("[E2E] 列表/stat 通过：id={} name={}", st.id, st.name);

    // ───── 6. 直链 + 下载逐字节校验 ─────
    let link = drive
        .direct_link(&format!("/{prefix}/{name}"))
        .await
        .map_err(|e| format!("direct_link：{e}"))?;
    chk!(link.url.starts_with("http"), "直链应为 http(s) URL");
    chk_eq!(link.size, content2.len() as u64, "直链大小");
    println!("[E2E] 直链获取成功（URL 长度 {}，不打印 URL）", link.url.len());
    let dest = local_dir.join("downloaded.txt");
    let n = drive
        .download(
            &format!("/{prefix}/{name}"),
            &dest,
            &DownloadOptions {
                segments: 4,
                segment_threshold: 0, // 强制走分段/区间路径，顺带验证 Range
                ..Default::default()
            },
            progress_noop(),
        )
        .await
        .map_err(|e| format!("download：{e}"))?;
    let got = std::fs::read(&dest).map_err(|e| format!("读下载文件：{e}"))?;
    chk_eq!(n as usize, content2.len(), "下载字节数");
    chk_eq!(got, content2, "下载内容应逐字节一致");
    println!("[E2E] 下载逐字节校验通过（{} 字节）", got.len());

    // ───── 7. 空文件上传（秒传路径）─────
    let empty_local = local_dir.join("e2e_empty.txt");
    std::fs::write(&empty_local, b"").map_err(|e| format!("写空文件：{e}"))?;
    let empty = drive
        .upload(&empty_local, &format!("/{prefix}"), &UploadOptions::default(), progress_noop())
        .await
        .map_err(|e| format!("upload 空文件：{e}"))?;
    chk_eq!(empty.size, 0, "空文件大小");
    chk_eq!(empty.name, "e2e_empty.txt", "空文件名");
    println!("[E2E] 空文件上传通过：id={}", empty.id);

    // ───── 8. 分片上传（17MB + 1KB = 2 片）─────
    let big_len = 17 * 1024 * 1024 + 1024;
    let big_local = local_dir.join("e2e_big.bin");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&big_local).map_err(|e| format!("建大文件：{e}"))?;
        let head = format!("pan123-e2e-big-{}\n", rand_hex(12));
        f.write_all(head.as_bytes()).map_err(|e| format!("写大文件：{e}"))?;
        let chunk = vec![b'Z'; 1024 * 1024];
        let mut left = big_len - head.len();
        while left > 0 {
            let n = left.min(chunk.len());
            f.write_all(&chunk[..n]).map_err(|e| format!("写大文件：{e}"))?;
            left -= n;
        }
    }
    let big = drive
        .upload(&big_local, &format!("/{prefix}"), &UploadOptions::default(), progress_noop())
        .await
        .map_err(|e| format!("upload 17MB 分片：{e}"))?;
    chk_eq!(big.size, big_len as u64, "分片上传大小");
    chk_eq!(big.name, "e2e_big.bin", "分片上传文件名");
    println!("[E2E] 分片上传通过：id={} size={}", big.id, big.size);

    // ───── 9. 重命名 ─────
    let renamed = drive
        .rename(&format!("/{prefix}/{name}"), "e2e_renamed.txt")
        .await
        .map_err(|e| format!("rename：{e}"))?;
    chk_eq!(renamed.name, "e2e_renamed.txt", "改名后名称");
    chk_eq!(renamed.path, format!("/{prefix}/e2e_renamed.txt"), "改名后路径");
    let st2 = drive
        .stat(&format!("/{prefix}/e2e_renamed.txt"))
        .await
        .map_err(|e| format!("stat 改名后：{e}"))?;
    chk_eq!(st2.id, renamed.id, "改名后 id 不变");
    println!("[E2E] 重命名通过：{}", renamed.path);

    // ───── 10. 移动 / 复制 ─────
    let moved = drive
        .move_entries(
            &[format!("/{prefix}/e2e_renamed.txt")],
            &format!("/{prefix}/sub"),
        )
        .await
        .map_err(|e| format!("move_entries：{e}"))?;
    chk!(moved.is_ok(), "移动失败：{}", moved.summary());
    let sub_list = drive
        .list(&format!("/{prefix}/sub"))
        .await
        .map_err(|e| format!("list sub：{e}"))?;
    let moved_entry = sub_list
        .iter()
        .find(|e| e.name == "e2e_renamed.txt")
        .cloned()
        .ok_or("移动后子目录应出现文件")?;
    println!("[E2E] 移动通过（子目录 id={}）", moved_entry.id);

    let copied = drive
        .copy_entries(
            &[format!("/{prefix}/sub/e2e_renamed.txt")],
            &format!("/{prefix}"),
        )
        .await
        .map_err(|e| format!("copy_entries：{e}"))?;
    chk!(copied.is_ok(), "复制失败：{}", copied.summary());
    let after_copy = drive
        .list(&format!("/{prefix}"))
        .await
        .map_err(|e| format!("list after copy：{e}"))?;
    let copied_entry = after_copy
        .iter()
        .find(|e| e.name == "e2e_renamed.txt")
        .cloned()
        .ok_or("复制后目标目录应出现文件")?;
    chk!(
        copied_entry.id != moved_entry.id,
        "复制应生成新 id（{} == {}）",
        copied_entry.id,
        moved_entry.id
    );
    println!("[E2E] 复制通过（新 id={}）", copied_entry.id);

    // ───── 11. 搜索（限定目录；索引有延迟 → 重试）─────
    let mut hits = Vec::new();
    for attempt in 0..12 {
        hits = drive
            .search("e2e_", &format!("/{prefix}"))
            .await
            .map_err(|e| format!("search：{e}"))?;
        if hits.iter().any(|e| e.name == "e2e_big.bin") {
            break;
        }
        println!("[E2E] 搜索索引尚未包含 e2e_big.bin（第 {} 次），1s 后重试…", attempt + 1);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    chk!(!hits.is_empty(), "搜索应返回自己前缀下的文件");
    chk!(
        hits.iter()
            .all(|e| e.path.starts_with(&format!("/{prefix}/")) || e.path == format!("/{prefix}")),
        "限定目录搜索的结果路径应位于该目录下：{:?}",
        hits.iter().map(|e| &e.path).collect::<Vec<_>>()
    );
    chk!(
        hits.iter().any(|e| e.name == "e2e_big.bin"),
        "搜索应命中 e2e_big.bin（等待索引后仍未命中，命中：{:?}）",
        hits.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    println!("[E2E] 搜索通过（{} 条，含子目录递归结果）", hits.len());

    // ───── 12. 分享：创建 / 列表 / 取消 ─────
    let share: ShareInfo = drive
        .create_share(
            &[format!("/{prefix}/e2e_big.bin")],
            &ShareOptions {
                expire_days: 1,
                password: Some("abcd".into()),
                title: format!("{prefix}_share"),
            },
        )
        .await
        .map_err(|e| format!("create_share：{e}"))?;
    chk!(
        !share.share_id.is_empty() || !share.url.is_empty(),
        "分享应返回 id 或链接"
    );
    chk_eq!(share.password, "abcd", "分享提取码");
    chk!(share.expire_at.is_some(), "1 天分享应有过期时间");
    guard.share_ids = vec![share.share_id.clone()];
    println!("[E2E] 创建分享通过：id={}（不打印分享链接）", share.share_id);
    let shares = drive.list_shares().await.map_err(|e| format!("list_shares：{e}"))?;
    chk!(
        shares
            .iter()
            .any(|s| s.share_id == share.share_id || s.title == share.title),
        "分享列表应包含刚创建的分享"
    );
    let cancel = drive
        .cancel_shares(&[share.share_id.clone()])
        .await
        .map_err(|e| format!("cancel_shares：{e}"))?;
    chk!(cancel.is_ok(), "取消分享失败：{}", cancel.summary());
    guard.share_ids.clear();
    println!("[E2E] 分享列表/取消通过");

    // ───── 13. 写权限探测 ─────
    let probe = drive.write_probe().await.map_err(|e| format!("write_probe：{e}"))?;
    chk!(probe.contains("写权限正常"), "写权限探测返回异常：{probe}");
    println!("[E2E] 写权限探测通过：{probe}");

    // ───── 14. 回收站（无权益账号为空，有权益账号才可能出现）─────
    let rec = drive.recycle_list().await.map_err(|e| format!("recycle_list：{e}"))?;
    println!(
        "[E2E] 回收站列表：{} 条（无回收站权益的账号删除即永久清理，此处为空属正常）",
        rec.len()
    );

    // ───── 15. 删除自己前缀的临时目录 ─────
    let del = drive
        .delete(&[format!("/{prefix}")])
        .await
        .map_err(|e| format!("delete /{prefix}：{e}"))?;
    chk!(del.is_ok(), "删除临时目录失败：{}", del.summary());
    let after_del = drive.list("/").await.map_err(|e| format!("list after delete：{e}"))?;
    chk!(
        !after_del
            .iter()
            .any(|e| e.name == prefix || e.name.starts_with(&format!("{prefix}_"))),
        "删除后根目录不应再有测试前缀"
    );
    println!("[E2E] 删除临时目录通过");

    // ───── 16. 退出登录（只清本地）─────
    drive.logout().await.map_err(|e| format!("logout：{e}"))?;
    let err = drive.account().await.err().ok_or("logout 后 account 仍成功")?;
    chk!(err.is_auth(), "logout 后 account 应返回 Auth：{err}");
    println!("[E2E] 退出登录通过（仅清本地）");

    Ok(())
}

/// 让 `ShareInfo` 在测试文件里被引用（类型占位）。
#[allow(dead_code)]
fn _share_info_type_hint(_s: &ShareInfo) {}
