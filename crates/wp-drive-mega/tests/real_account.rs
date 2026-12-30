//! 真实账号 E2E（`#[ignore]`，不随 `cargo test` 默认运行）。
//!
//! 运行方式（凭据只放环境变量/临时文件，**不要**写进仓库）：
//!
//! ```bash
//! # 方式 A：内置浏览器登录后导入的会话 JSON（推荐；含 sid 与 k）
//! MEGA_LOGIN_FILE=/tmp/mega_login.json \
//!   cargo test -p wp-drive-mega --test real_account -- --ignored --nocapture
//!
//! # 方式 B：直接给会话 JSON
//! MEGA_LOGIN='{"sid":"<sid>","k":[<4 个 u32>],"handle":"<handle>"}' \
//!   cargo test -p wp-drive-mega --test real_account -- --ignored --nocapture
//!
//! # 方式 C：邮箱:口令（走 v1/v2 口令登录；MFA 账号不支持）
//! MEGA_LOGIN='demo@example.com:password' \
//!   cargo test -p wp-drive-mega --test real_account -- --ignored --nocapture
//! ```
//!
//! 测试数据统一前缀 `mega_e2e_<随机 hex>`；结束只清理自己的前缀（根目录 + 回收站 +
//! 本次在根下复制的副本），**绝不**清空用户回收站或删除用户真实文件。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use futures_util::FutureExt;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::Drive;
use wp_drive::DriveInit;
use wp_drive_mega::{create_drive, MegaDrive};

fn load_login() -> Option<String> {
    if let Ok(v) = std::env::var("MEGA_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(p) = std::env::var("MEGA_LOGIN_FILE") {
        if !p.trim().is_empty() {
            if let Ok(s) = std::fs::read_to_string(p.trim()) {
                if !s.trim().is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn progress_counter() -> (
    Arc<AtomicU64>,
    impl FnMut(u64, u64) -> bool + Send + 'static,
) {
    let calls = Arc::new(AtomicU64::new(0));
    let c = calls.clone();
    (calls, move |_done, _total| {
        c.fetch_add(1, Ordering::SeqCst);
        true
    })
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32 * 37 + seed as u32 * 11 + (i / 251) as u32) as u8)
        .collect()
}

struct Cleanup {
    prefix: String,
}

/// 等 `stat` 变为「不存在」（Mega 写入/删除后全树有短暂延迟）。
async fn wait_absent(drive: &Arc<MegaDrive>, path: &str) -> bool {
    for attempt in 0..10 {
        if drive.stat(path).await.is_err() {
            return true;
        }
        if attempt == 9 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let _ = drive.refresh_tree().await;
    }
    false
}

/// 等 `stat` 变为「存在」。
async fn wait_present(drive: &Arc<MegaDrive>, path: &str) -> bool {
    for attempt in 0..10 {
        if drive.stat(path).await.is_ok() {
            return true;
        }
        if attempt == 9 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let _ = drive.refresh_tree().await;
    }
    false
}

impl Cleanup {
    async fn run(&self, drive: &Arc<MegaDrive>) {
        // 先强制刷新，避免用到失败路径上的旧缓存
        let _ = drive.refresh_tree().await;
        let prefix_path = format!("/{}", self.prefix);
        // 1) 先把自己在根下创建过的条目（正常情况下都在 prefix 目录内）删掉
        if let Ok(entries) = drive.list("/").await {
            for e in &entries {
                if e.name == self.prefix || e.name.starts_with(&format!("{}_", self.prefix)) {
                    let _ = drive.delete(std::slice::from_ref(&e.path)).await;
                }
            }
        }
        // 2) prefix 目录（含内部副本）→ 回收站 → 彻底删除
        if drive.stat(&prefix_path).await.is_ok() {
            let _ = drive.delete(std::slice::from_ref(&prefix_path)).await;
        }
        // 3) 回收站里只挑「本次前缀」的条目彻底删除（绝不碰其它条目）
        for _ in 0..3 {
            let Ok(items) = drive.recycle_list().await else {
                break;
            };
            let mine: Vec<String> = items
                .iter()
                .filter(|r| r.name == self.prefix || r.name.starts_with(&format!("{}_", self.prefix)))
                .map(|r| r.id.clone())
                .collect();
            if mine.is_empty() {
                break;
            }
            let _ = drive.recycle_delete(&mine).await;
        }
    }
}

#[test]
#[ignore]
fn mega_e2e_full_cycle() {
    let Some(login) = load_login() else {
        panic!(
            "缺少凭据：请设置 MEGA_LOGIN 或 MEGA_LOGIN_FILE（会话 JSON 或 邮箱:口令）"
        );
    };
    let data_dir = std::env::temp_dir().join(format!(
        "mega_e2e_data_{}",
        wp_core::util::random_hex(6)
    ));
    std::fs::create_dir_all(&data_dir).unwrap();
    let drive = create_drive(DriveInit {
        id: "mega_e2e".into(),
        name: "Mega E2E".into(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建 Mega 适配器失败");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let mut passed = 0usize;
        macro_rules! pass {
            ($name:expr) => {{
                passed += 1;
                println!("[PASS] {}", $name);
            }};
        }

        let prefix = format!("mega_e2e_{}", wp_core::util::random_hex(6));
        let cleanup = Cleanup {
            prefix: prefix.clone(),
        };
        let result = std::panic::AssertUnwindSafe(async {
        let root_path = format!("/{prefix}");
        let sub_name = format!("sub_{}", wp_core::util::random_hex(4));
        let sub_path = format!("{root_path}/{sub_name}");
        let copy_name = format!("copy_{}", wp_core::util::random_hex(4));
        let copy_path = format!("{root_path}/{copy_name}");

        // ── 0) 登录 ─────────────────────────────────────────────
        let logged: wp_core::Result<wp_core::model::AccountInfo> = if login.contains("sid")
            && (login.trim_start().starts_with('{') || login.contains("sid="))
        {
            drive.login_cookie(&login).await
        } else if let Some((email, password)) = login.trim().split_once(':') {
            if email.contains('@') {
                drive.login_password(email.trim(), password).await
            } else {
                drive.login_cookie(&login).await
            }
        } else {
            drive.login_cookie(&login).await
        };
        let account = match logged {
            Ok(a) => a,
            Err(e) => panic!("Mega 登录失败：{e}"),
        };
        assert!(!account.user_id.trim().is_empty(), "账号缺少 user_id");
        println!(
            "[INFO] 账号：{}（{}）容量：{:?}",
            account.display_name, account.user_name, account.quota
        );
        pass!("登录 + 账号信息（ug）");

        // ── 1) 容量（uq，真实接口）──────────────────────────────
        if let Some(q) = &account.quota {
            assert!(q.total > 0, "容量 total 应为正数");
            assert!(q.used <= q.total, "已用容量不应超过总量");
            pass!("容量查询（uq：mstrg/cstrg）");
        } else {
            println!("[INFO] uq 未返回容量（账号可能无配额字段），跳过容量断言");
        }

        // ── 2) 建目录（逐级 ensure_dir + a:"p"）──────────────────
        let d1 = drive.ensure_dir(&root_path).await.expect("创建测试根目录失败");
        assert_eq!(d1.id.len(), 8, "Mega 目录 handle 应为 8 字符");
        assert!(d1.is_dir);
        let d2 = drive.ensure_dir(&sub_path).await.expect("创建子目录失败");
        assert!(d2.is_dir);
        let listed = drive.list(&root_path).await.unwrap();
        assert!(
            listed.iter().any(|e| e.name == sub_name && e.is_dir),
            "list 应看到子目录"
        );
        pass!("新建目录 + 列目录（a:p / a:f）");

        // ── 3) 上传小文件（含 0x00 字节）→ stat → 下载校验 ──────
        let small_name = format!("{prefix}_small.bin");
        let small_plain = pattern(64 * 1024 + 13, 3);
        let small_local: PathBuf = data_dir.join("upload_small.bin");
        std::fs::write(&small_local, &small_plain).unwrap();
        let (calls, prog) = progress_counter();
        let entry = drive
            .upload(
                &small_local,
                &root_path,
                &UploadOptions {
                    rename_to: Some(small_name.clone()),
                    ..Default::default()
                },
                Box::new(prog),
            )
            .await
            .expect("上传小文件失败");
        assert_eq!(entry.name, small_name);
        assert_eq!(entry.size, small_plain.len() as u64);
        assert!(!entry.is_dir);
        assert!(calls.load(Ordering::SeqCst) >= 1, "上传应触发进度回调");
        let st = drive.stat(&format!("{root_path}/{small_name}")).await.unwrap();
        assert_eq!(st.id, entry.id);
        assert_eq!(st.size, small_plain.len() as u64);
        let dl_small: PathBuf = data_dir.join("dl_small.bin");
        let (dcalls, dprog) = progress_counter();
        let n = drive
            .download(
                &format!("{root_path}/{small_name}"),
                &dl_small,
                &DownloadOptions {
                    save_as: Some(dl_small.clone()),
                    resume: false,
                    ..Default::default()
                },
                Box::new(dprog),
            )
            .await
            .expect("下载小文件失败");
        assert_eq!(n, small_plain.len() as u64);
        assert!(dcalls.load(Ordering::SeqCst) >= 1, "下载应触发进度回调");
        assert_eq!(std::fs::read(&dl_small).unwrap(), small_plain, "小文件逐字节校验失败");
        pass!("上传 64KB（含 0x00）→ stat → 下载逐字节一致");

        // ── 4) 上传 0 字节文件 → 下载 0 字节 ─────────────────────
        let empty_name = format!("{prefix}_empty.txt");
        let empty_local: PathBuf = data_dir.join("upload_empty.bin");
        std::fs::write(&empty_local, b"").unwrap();
        let empty_entry = drive
            .upload(
                &empty_local,
                &root_path,
                &UploadOptions {
                    rename_to: Some(empty_name.clone()),
                    ..Default::default()
                },
                Box::new(|_, _| true),
            )
            .await
            .expect("上传 0 字节文件失败");
        assert_eq!(empty_entry.size, 0);
        let dl_empty: PathBuf = data_dir.join("dl_empty.bin");
        let n = drive
            .download(
                &format!("{root_path}/{empty_name}"),
                &dl_empty,
                &DownloadOptions {
                    save_as: Some(dl_empty.clone()),
                    resume: true,
                    ..Default::default()
                },
                Box::new(|_, _| true),
            )
            .await
            .expect("下载 0 字节文件失败");
        assert_eq!(n, 0);
        assert_eq!(std::fs::read(&dl_empty).unwrap().len(), 0);
        pass!("0 字节文件上传/下载");

        // ── 5) 上传 >1MB 文件（两块 MAC）→ 断点续传下载校验 ─────
        let big_name = format!("{prefix}_big.bin");
        let big_plain = pattern(0x100000 + 12345, 198);
        let big_local: PathBuf = data_dir.join("upload_big.bin");
        std::fs::write(&big_local, &big_plain).unwrap();
        let big_entry = drive
            .upload(
                &big_local,
                &root_path,
                &UploadOptions {
                    rename_to: Some(big_name.clone()),
                    ..Default::default()
                },
                Box::new(|_, _| true),
            )
            .await
            .expect("上传 >1MB 文件失败");
        assert_eq!(big_entry.size, big_plain.len() as u64);
        // 预先写入前 256 字节明文，模拟断点；下载器应从 16 字节对齐处续传并解密剩余部分
        let dl_big: PathBuf = data_dir.join("dl_big.bin");
        std::fs::write(&dl_big, &big_plain[..256]).unwrap();
        let n = drive
            .download(
                &format!("{root_path}/{big_name}"),
                &dl_big,
                &DownloadOptions {
                    save_as: Some(dl_big.clone()),
                    resume: true,
                    ..Default::default()
                },
                Box::new(|_, _| true),
            )
            .await
            .expect("断点续传下载失败");
        assert_eq!(n, big_plain.len() as u64);
        assert_eq!(
            std::fs::read(&dl_big).unwrap(),
            big_plain,
            "1MB+ 文件（两块 MAC）下载/续传逐字节校验失败"
        );
        pass!("上传 1.05MB（两块 CBC-MAC）→ 断点续传下载逐字节一致");

        // ── 6) 重命名（保留属性）→ 搜索 ──────────────────────────
        let renamed = format!("{prefix}_renamed.bin");
        let r = drive
            .rename(&format!("{root_path}/{small_name}"), &renamed)
            .await
            .expect("重命名失败");
        assert_eq!(r.name, renamed);
        assert!(
            wait_absent(&drive, &format!("{root_path}/{small_name}")).await,
            "重命名后旧路径不应还能 stat"
        );
        let hits = drive.search(&prefix, "/").await.expect("搜索失败");
        assert!(
            hits.iter().any(|e| e.name == renamed),
            "搜索应命中重命名后的文件（本地全树匹配）"
        );
        let hits_sub = drive
            .search(&prefix, &root_path)
            .await
            .expect("限定目录搜索失败");
        assert!(hits_sub.iter().all(|e| e.path.starts_with(&root_path)));
        pass!("重命名（a:a）保留属性 + 搜索");

        // ── 7) 移动 → 复制（服务端复制）──────────────────────────
        let moved = drive
            .move_entries(
                &[format!("{root_path}/{renamed}")],
                &sub_path,
            )
            .await
            .expect("移动失败");
        assert_eq!(moved.failed, 0, "移动失败：{:?}", moved.errors);
        assert!(
            wait_present(&drive, &format!("{sub_path}/{renamed}")).await,
            "移动后新路径应可 stat"
        );
        let copy_dest = drive.ensure_dir(&copy_path).await.unwrap();
        assert!(copy_dest.is_dir);
        let copied = drive
            .copy_entries(&[format!("{sub_path}/{renamed}")], &copy_path)
            .await
            .expect("复制文件失败");
        assert_eq!(copied.failed, 0, "复制文件失败：{:?}", copied.errors);
        let copied_dir = drive
            .copy_entries(&[sub_path.clone()], &copy_path)
            .await
            .expect("复制目录失败");
        assert_eq!(copied_dir.failed, 0, "复制目录失败：{:?}", copied_dir.errors);
        let copy_list = drive.list(&copy_path).await.unwrap();
        assert!(
            copy_list.iter().any(|e| e.name == renamed && !e.is_dir),
            "复制目标应含复制的文件：{:?}",
            copy_list.iter().map(|e| e.name.clone()).collect::<Vec<_>>()
        );
        assert!(
            copy_list.iter().any(|e| e.name == sub_name && e.is_dir),
            "复制目标应含复制的目录：{:?}",
            copy_list.iter().map(|e| e.name.clone()).collect::<Vec<_>>()
        );
        // 复制出的文件内容可下载且与原文件一致
        let dl_copy: PathBuf = data_dir.join("dl_copy.bin");
        drive
            .download(
                &format!("{copy_path}/{renamed}"),
                &dl_copy,
                &DownloadOptions {
                    save_as: Some(dl_copy.clone()),
                    resume: false,
                    ..Default::default()
                },
                Box::new(|_, _| true),
            )
            .await
            .expect("下载复制出的文件失败");
        assert_eq!(std::fs::read(&dl_copy).unwrap(), small_plain);
        pass!("移动（a:m）+ 服务端复制文件/目录（a:p,sm:1,v:3）");

        // ── 8) 写权限探测（临时建 → 移回收站 → 彻底删）───────────
        let probe_name = drive.write_probe().await.expect("写权限探测失败");
        assert!(probe_name.starts_with(".wp_probe_"));
        let root_after = drive.list("/").await.unwrap();
        assert!(
            !root_after.iter().any(|e| e.name == probe_name),
            "写权限探测残留：{probe_name}"
        );
        pass!("write_probe（不留残留）");

        // ── 9) 回收站：删除 → 列表 → 恢复 → 再删 → 彻底删除 ──────
        let victim = format!("{sub_path}/{renamed}");
        let del = drive
            .delete(std::slice::from_ref(&victim))
            .await
            .expect("删除（移入回收站）失败");
        assert_eq!(del.failed, 0, "删除失败：{:?}", del.errors);
        assert!(wait_absent(&drive, &victim).await, "删除后不应还能 stat");
        let items = drive.recycle_list().await.expect("回收站列表失败");
        let item = items
            .iter()
            .find(|r| r.name == renamed)
            .unwrap_or_else(|| panic!("回收站未找到 {}：{:?}", renamed, items.iter().map(|r| r.name.clone()).collect::<Vec<_>>()));
        let victim_id = item.id.clone();
        let restored = drive
            .recycle_restore(std::slice::from_ref(&victim_id))
            .await
            .expect("回收站恢复失败");
        assert_eq!(restored.failed, 0, "恢复失败：{:?}", restored.errors);
        // Mega `a:"m"` 的目标是云盘根（/），不是原目录；所以恢复到 `/{renamed}`
        assert!(
            wait_present(&drive, &format!("/{renamed}")).await,
            "恢复后应回到云盘根（本适配器恢复到 /）"
        );
        // 再删一次并彻底删除
        drive
            .delete(&[format!("/{renamed}")])
            .await
            .unwrap();
        let items2 = drive.recycle_list().await.unwrap();
        let item2 = items2.iter().find(|r| r.name == renamed).expect("回收站应有条目");
        let del2 = drive
            .recycle_delete(std::slice::from_ref(&item2.id))
            .await
            .expect("彻底删除失败");
        assert_eq!(del2.failed, 0, "彻底删除失败：{:?}", del2.errors);
        let items3 = drive.recycle_list().await.unwrap();
        assert!(
            !items3.iter().any(|r| r.name == renamed && r.id == item2.id),
            "彻底删除后回收站不应再有该条目"
        );
        pass!("回收站：列表 / 恢复 / 彻底删除");
        })
        .catch_unwind()
        .await;

        // ── 10) 清理（仅本次前缀；无论成败都执行，避免云端残留）────────
        // 无论成败都清理（只删本次前缀），避免云端残留
        cleanup.run(&drive).await;
        let _ = drive.refresh_tree().await;
        if let Err(panic) = result {
            let _ = std::fs::remove_dir_all(&data_dir);
            std::panic::resume_unwind(panic);
        }
        let root_final = drive.list("/").await.unwrap();
        assert!(
            !root_final
                .iter()
                .any(|e| e.name == prefix || e.name.starts_with(&format!("{}_", prefix))),
            "根目录仍有本次测试残留"
        );
        let items_final = drive.recycle_list().await.unwrap();
        assert!(
            !items_final
                .iter()
                .any(|r| r.name == prefix || r.name.starts_with(&format!("{}_", prefix))),
            "回收站仍有本次测试残留"
        );
        pass!("清理：只删本次前缀（根 + 回收站），无残留");

        println!("[DONE] Mega 真机 E2E 通过 {} 项断言分组（前缀 {prefix}）", passed);
        let _ = std::fs::remove_dir_all(&data_dir);
    });
}

/// `MEGA_LOGIN` 缺失时本测试被 `#[ignore]` 跳过；单独验证辅助函数。
#[test]
fn pattern_is_deterministic() {
    let a = pattern(1024, 5);
    let b = pattern(1024, 5);
    assert_eq!(a, b);
    assert_ne!(a, pattern(1024, 6));
    assert_eq!(a.len(), 1024);
    let _ = Path::new("/");
}
