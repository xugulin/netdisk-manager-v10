//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实 OneDrive 个人账号）。
//!
//! 运行方式：
//!
//! ```bash
//! ONEDRIVE_LOGIN_FILE=/tmp/onedrive_login.json \
//!   cargo test -p wp-drive-onedrive --test real_account -- --ignored --nocapture
//! ```
//!
//! `ONEDRIVE_LOGIN_FILE` 指向内置浏览器登录回传 JSON（含 `access_token` / `refresh_token` /
//! `onedrive_token`，也兼容裸 `access_token` / `refresh_token`）；也可直接设 `ONEDRIVE_LOGIN`
//! 为整段 JSON 或令牌文本。测试只创建 `onedrive_e2e_*` 前缀的临时目录/文件、只清理**自己前缀**
//! 的条目与分享（根目录 + 回收站），**不会清空回收站里其它条目，也不会动用户已有真实文件**。
//!
//! 覆盖：登录/账号/容量、建目录（递归）、列目录、上传（小/大分块/0 字节）、下载（逐字节校验）、
//! 直链、改名、移动、复制、搜索、分享创建/列表/取消、删除进回收站、回收站列表/恢复/彻底删除、
//! write_probe、不支持项（categories/share_info/upload_records）如实返回 Unsupported、退出登录。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "onedrive_e2e_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("ONEDRIVE_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("ONEDRIVE_LOGIN_FILE") {
        if !path.trim().is_empty() {
            if let Ok(text) = std::fs::read_to_string(path.trim()) {
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

fn progress() -> wp_core::model::ProgressFn {
    Box::new(|_, _| true)
}

async fn wait_for<F, Fut>(mut f: F, tries: usize, what: &str) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for i in 0..tries {
        if f().await {
            return true;
        }
        eprintln!("等待 {what}（{}/{}）…", i + 1, tries);
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    false
}

/// 清理历史遗留的本测试前缀条目（根目录 + 回收站 + 本程序创建的分享），不碰其它文件。
async fn cleanup(drive: &dyn Drive) {
    if let Ok(shares) = drive.list_shares().await {
        let ids: Vec<String> = shares
            .iter()
            .filter(|s| s.title.starts_with(PREFIX))
            .map(|s| s.share_id.clone())
            .collect();
        if !ids.is_empty() {
            let _ = drive.cancel_shares(&ids).await;
        }
    }
    if let Ok(root) = drive.list("/").await {
        let paths: Vec<String> = root
            .iter()
            .filter(|e| e.name.starts_with(PREFIX))
            .map(|e| e.path.clone())
            .collect();
        if !paths.is_empty() {
            let _ = drive.delete(&paths).await;
        }
    }
    // 回收站索引略有延迟：重试几次，只清 onedrive_e2e_* 前缀
    for _ in 0..4 {
        let Ok(items) = drive.recycle_list().await else {
            break;
        };
        let ids: Vec<String> = items
            .iter()
            .filter(|r| r.name.starts_with(PREFIX))
            .map(|r| r.id.clone())
            .collect();
        if ids.is_empty() {
            break;
        }
        let _ = drive.recycle_delete(&ids).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

fn has_prefix_entry(entries: &[wp_core::model::RemoteEntry]) -> bool {
    entries.iter().any(|e| e.name.starts_with(PREFIX))
}

#[tokio::test]
#[ignore = "需要真实 OneDrive 账号（设置 ONEDRIVE_LOGIN 或 ONEDRIVE_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 ONEDRIVE_LOGIN / ONEDRIVE_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-onedrive-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_onedrive::create(DriveInit {
        id: "onedrive".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建适配器");

    // ── 1. 登录 + 账号信息 ──
    let acc = drive.login_cookie(&login).await.expect("登录");
    cleanup(drive.as_ref()).await;
    eprintln!(
        "账号：{}（{}），容量={:?}",
        acc.display_name, acc.user_name, acc.quota
    );
    assert!(!acc.display_name.trim().is_empty(), "display_name 不应为空");
    assert!(
        acc.user_name.contains('@'),
        "user_name 应为微软账号邮箱/UPN：{}",
        acc.user_name
    );
    assert!(!acc.user_id.trim().is_empty(), "user_id 不应为空");
    let acc2 = drive.account().await.expect("account 二次调用");
    assert_eq!(acc.display_name, acc2.display_name);
    assert_eq!(acc.user_id, acc2.user_id);
    let quota = acc.quota.expect("应返回容量（Graph /me/drive quota）");
    assert!(quota.total > 0, "容量 total 应 > 0");
    assert!(quota.used <= quota.total, "已用不应超过总量");
    assert!(quota.free > 0, "剩余容量应 > 0");

    // ── 2. 根 stat / 列根目录 ──
    let root = drive.stat("/").await.expect("stat /");
    assert!(root.is_dir);
    assert_eq!(root.path, "/");
    let root_children = drive.list("/").await.expect("list /");
    assert!(
        root_children.iter().all(|e| e.path.starts_with('/')),
        "逻辑路径应以 / 开头"
    );

    // ── 3. 递归建目录 + 列目录 ──
    let hex = wp_core::util::random_hex(6);
    let dir_name = format!("{PREFIX}{hex}");
    let dir = format!("/{dir_name}");
    let sub = format!("{dir}/sub/deep");
    let made = drive.ensure_dir(&sub).await.expect("ensure_dir 递归");
    assert!(made.is_dir, "ensure_dir 应返回目录");
    let root_after = drive.list("/").await.expect("list / after mkdir");
    assert!(
        root_after.iter().any(|e| e.name == dir_name && e.is_dir),
        "根目录应出现测试目录"
    );

    // ── 4. 上传：小文件 / 0 字节 / 5 MiB 分块 ──
    let work = std::env::temp_dir().join(format!(
        "wp-onedrive-e2e-files-{}-{}",
        std::process::id(),
        hex
    ));
    std::fs::create_dir_all(&work).unwrap();
    let small_local = work.join("hello.txt");
    let small_data = format!("hello onedrive e2e {hex}\n").into_bytes();
    std::fs::write(&small_local, &small_data).unwrap();
    let up_small = drive
        .upload(&small_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传小文件");
    assert_eq!(up_small.name, "hello.txt");
    assert_eq!(up_small.path, format!("{dir}/hello.txt"));
    assert!(!up_small.is_dir);
    assert_eq!(up_small.size, small_data.len() as u64);
    let st = drive.stat(&format!("{dir}/hello.txt")).await.expect("stat 小文件");
    assert_eq!(st.size, small_data.len() as u64);
    assert_eq!(st.id, up_small.id);

    // 0 字节（走简单上传）
    let zero_local = work.join("zero.bin");
    std::fs::write(&zero_local, b"").unwrap();
    let up_zero = drive
        .upload(&zero_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 0 字节");
    assert_eq!(up_zero.size, 0);
    assert_eq!(up_zero.name, "zero.bin");

    // 5 MiB（>4 MiB 阈值 → createUploadSession + 分块）
    let big_local = work.join("big.bin");
    let big_len: usize = 5 * 1024 * 1024 + 12345;
    let mut big_data = vec![0u8; big_len];
    for (i, b) in big_data.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    std::fs::write(&big_local, &big_data).unwrap();
    let up_big = drive
        .upload(&big_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 5 MiB 分块");
    assert_eq!(up_big.size, big_len as u64);
    assert_eq!(up_big.name, "big.bin");
    let st_big = drive.stat(&format!("{dir}/big.bin")).await.expect("stat big.bin");
    assert_eq!(st_big.size, big_len as u64);

    // ── 5. 列目录（应看到 3 个文件 + 子目录）──
    let listed = drive.list(&dir).await.expect("list 测试目录");
    let names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"hello.txt"), "目录应含 hello.txt：{names:?}");
    assert!(names.contains(&"zero.bin"), "目录应含 zero.bin：{names:?}");
    assert!(names.contains(&"big.bin"), "目录应含 big.bin：{names:?}");
    assert!(listed.iter().any(|e| e.name == "sub" && e.is_dir), "应含 sub 目录");

    // ── 6. 下载（逐字节校验）+ 直链 ──
    let link = drive.direct_link(&format!("{dir}/hello.txt")).await.expect("直链");
    assert!(link.url.starts_with("https://"), "直链应为 https：{}", link.url);
    assert_eq!(link.size, small_data.len() as u64);
    assert_eq!(link.file_name, "hello.txt");
    assert!(link.expire_at.is_some(), "直链应带过期时间");

    let dl_out = work.join("downloaded.txt");
    let n = drive
        .download(
            &format!("{dir}/hello.txt"),
            &dl_out,
            &DownloadOptions::default(),
            progress(),
        )
        .await
        .expect("下载小文件");
    assert_eq!(n, small_data.len() as u64);
    let got = std::fs::read(&dl_out).unwrap();
    assert_eq!(got, small_data, "下载内容应逐字节一致");

    let dl_big = work.join("downloaded_big.bin");
    let n2 = drive
        .download(
            &format!("{dir}/big.bin"),
            &dl_big,
            &DownloadOptions::default(),
            progress(),
        )
        .await
        .expect("下载 5 MiB");
    assert_eq!(n2, big_len as u64);
    let got_big = std::fs::read(&dl_big).unwrap();
    assert_eq!(got_big.len(), big_len);
    assert_eq!(got_big, big_data, "大文件下载应逐字节一致");

    // ── 7. 改名 ──
    let renamed = drive
        .rename(&format!("{dir}/hello.txt"), "renamed.txt")
        .await
        .expect("改名");
    assert_eq!(renamed.name, "renamed.txt");
    assert_eq!(renamed.path, format!("{dir}/renamed.txt"));
    assert!(drive.stat(&format!("{dir}/hello.txt")).await.is_err(), "旧路径应不存在");
    let st2 = drive.stat(&format!("{dir}/renamed.txt")).await.expect("stat renamed");
    assert_eq!(st2.size, small_data.len() as u64);

    // ── 8. 复制（Graph 异步 copy + 轮询）──
    let copy_rep = drive
        .copy_entries(&[format!("{dir}/renamed.txt")], &sub)
        .await
        .expect("复制");
    assert!(copy_rep.is_ok(), "复制应成功：{}", copy_rep.summary());
    let copied = drive.stat(&format!("{sub}/renamed.txt")).await.expect("stat 复制结果");
    assert_eq!(copied.size, small_data.len() as u64);

    // ── 9. 移动（zero.bin → sub；避免与 sub 里已复制的同名文件冲突）──
    let move_rep = drive
        .move_entries(&[format!("{dir}/zero.bin")], &sub)
        .await
        .expect("移动");
    assert!(move_rep.is_ok(), "移动应成功：{}", move_rep.summary());
    let moved = drive.stat(&format!("{sub}/zero.bin")).await.expect("stat 移动结果");
    assert_eq!(moved.name, "zero.bin");
    assert_eq!(moved.size, 0);
    assert!(drive.stat(&format!("{dir}/zero.bin")).await.is_err(), "移动后旧路径应不存在");

    // ── 10. 搜索（真实接口；新建文件可能有索引延迟，不因未命中判失败）──
    let hits = drive.search("onedrive_e2e", "/").await.expect("全盘搜索");
    if hits.is_empty() {
        eprintln!("提示：搜索 onedrive_e2e 暂未命中（新建条目索引延迟，属正常）");
    } else {
        assert!(
            hits.iter().any(|e| e.name.contains("onedrive_e2e") || e.name == dir_name),
            "搜索结果应包含测试目录/文件"
        );
    }
    // 限定目录搜索（同样可能有索引延迟；不强制命中）
    let _ = drive.search("renamed", &dir).await.expect("目录内搜索");
    // 用账号里既有内容验证搜索接口本身（若账号有「教程」目录则必命中）
    if let Ok(real) = drive.search("教程", "/").await {
        if !real.is_empty() {
            eprintln!("搜索接口验证：搜「教程」命中 {} 条", real.len());
            assert!(
                real.iter().any(|e| e.path.contains("教程") || e.name.contains("教程") || e.name.contains("淘宝")),
                "搜「教程」的结果应与其相关：{:?}",
                real.iter().map(|e| e.path.clone()).collect::<Vec<_>>()
            );
        }
    }

    // ── 11. 分享创建 / 列表 / 取消 ──
    let share = drive
        .create_share(&[format!("{dir}/renamed.txt")], &ShareOptions::default())
        .await
        .expect("创建分享");
    assert!(!share.share_id.is_empty(), "share_id 不应为空");
    assert!(
        share.url.starts_with("https://1drv.ms/") || share.url.starts_with("https://"),
        "分享链接应为 https：{}",
        share.url
    );
    let shares = drive.list_shares().await.expect("列出分享");
    assert!(
        shares.iter().any(|s| s.share_id == share.share_id),
        "list_shares 应包含刚创建的分享"
    );
    let cancel = drive.cancel_shares(&[share.share_id.clone()]).await.expect("取消分享");
    assert!(cancel.is_ok(), "取消分享应成功：{}", cancel.summary());
    let shares2 = drive.list_shares().await.expect("列出分享 after cancel");
    assert!(
        !shares2.iter().any(|s| s.share_id == share.share_id),
        "取消后不应再列出该分享"
    );

    // ── 12. 删除 → 回收站列表 → 恢复 → 再删 → 彻底删除 ──
    let del_rep = drive.delete(&[dir.clone()]).await.expect("删除测试目录");
    assert!(del_rep.is_ok(), "删除应成功：{}", del_rep.summary());
    assert!(
        wait_for(
            || async {
                match drive.list("/").await {
                    Ok(v) => !has_prefix_entry(&v),
                    Err(_) => false,
                }
            },
            10,
            "根目录消失",
        )
        .await,
        "删除后根目录不应再有测试目录"
    );
    let mut recycled: Vec<wp_core::model::RecycleEntry> = Vec::new();
    for i in 0..10 {
        if let Ok(v) = drive.recycle_list().await {
            recycled = v.iter().filter(|r| r.name == dir_name).cloned().collect();
            if !recycled.is_empty() {
                break;
            }
        }
        eprintln!("等待 回收站出现测试目录（{}/10）…", i + 1);
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    assert!(!recycled.is_empty(), "回收站应出现刚删除的测试目录");
    let rid = recycled[0].id.clone();
    assert!(!rid.is_empty());
    assert_eq!(recycled[0].name, dir_name);
    assert!(recycled[0].is_dir, "应识别为目录");
    assert!(recycled[0].deleted_at.is_some(), "应有删除时间");
    let restore_rep = drive.recycle_restore(&[rid.clone()]).await.expect("回收站恢复");
    assert!(restore_rep.is_ok(), "恢复应成功：{}", restore_rep.summary());
    assert!(
        wait_for(
            || async { drive.stat(&dir).await.is_ok() },
            12,
            "恢复后目录回来",
        )
        .await,
        "恢复后测试目录应重新出现"
    );
    // 再删一次，然后彻底删除（只删我们自己的条目）
    let del_rep2 = drive.delete(&[dir.clone()]).await.expect("再次删除");
    assert!(del_rep2.is_ok());
    let mut rid2 = String::new();
    for i in 0..10 {
        if let Ok(v) = drive.recycle_list().await {
            if let Some(r) = v.iter().find(|r| r.name == dir_name) {
                rid2 = r.id.clone();
                break;
            }
        }
        eprintln!("等待 回收站再次出现（{}/10）…", i + 1);
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    assert!(!rid2.is_empty(), "二次删除后回收站应出现测试目录");
    let perm = drive.recycle_delete(&[rid2]).await.expect("彻底删除");
    assert!(perm.is_ok(), "彻底删除应成功：{}", perm.summary());
    assert!(
        wait_for(
            || async {
                match drive.recycle_list().await {
                    Ok(v) => !v.iter().any(|r| r.name == dir_name),
                    Err(_) => false,
                }
            },
            10,
            "回收站清除测试目录",
        )
        .await,
        "彻底删除后回收站不应再有测试目录"
    );

    // ── 13. write_probe（临时建→删→清理）──
    let probe = drive.write_probe().await.expect("write_probe");
    assert!(probe.contains("正常"), "write_probe 应报告正常：{probe}");
    let root_after_probe = drive.list("/").await.unwrap_or_default();
    assert!(
        !root_after_probe.iter().any(|e| e.name.starts_with(".wp_probe_")),
        "write_probe 不应留下探测目录"
    );

    // ── 14. 不支持项必须如实 Unsupported ──
    let e = drive.category_list("video").await.unwrap_err();
    assert!(matches!(e, wp_core::Error::Unsupported(_)), "分类浏览应 Unsupported：{e}");
    let e = drive.upload_records(10).await.unwrap_err();
    assert!(matches!(e, wp_core::Error::Unsupported(_)), "上传记录应 Unsupported：{e}");
    let e = drive.share_info("https://1drv.ms/x", "").await.unwrap_err();
    assert!(matches!(e, wp_core::Error::Unsupported(_)), "分享解析应 Unsupported：{e}");

    // ── 15. 清理（只清自己前缀）──
    cleanup(drive.as_ref()).await;
    assert!(
        wait_for(
            || async {
                match drive.list("/").await {
                    Ok(v) => !has_prefix_entry(&v),
                    Err(_) => false,
                }
            },
            10,
            "最终清理",
        )
        .await,
        "最终清理后根目录不应残留测试目录"
    );

    // ── 16. 退出登录只清本地 ──
    drive.logout().await.expect("logout");
    assert!(drive.account().await.is_err(), "退出登录后 account 应返回错误");
    let _ = std::fs::remove_dir_all(&work);
    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("OneDrive 真实账号 E2E 全部通过 ✔");
}
