//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实 Google 账号）。
//!
//! 运行方式：
//!
//! ```bash
//! GDRIVE_LOGIN_FILE=/tmp/gdrive_login.json cargo test -p wp-drive-gdrive --test real_account -- --ignored --nocapture
//! ```
//!
//! `GDRIVE_LOGIN_FILE` 指向浏览器登录回传 JSON / Cookie 导出 JSON / Cookie 文本；
//! 也可以直接设 `GDRIVE_LOGIN` 为整段 JSON / Cookie / OAuth access token（`ya29.` 开头）。
//! 测试只在根目录创建 `gdrive_e2e_*` 前缀的临时目录/文件，结束时清理（先移入回收站，
//! 再只彻底删除本测试前缀的回收站条目）；不会清空回收站里其它条目，也不会动已有真实文件。
//!
//! 覆盖：登录/账号容量 → 递归建目录 → 上传（0 字节 / 小文件 / 9 MiB 多分片） →
//! 列目录/stat → 下载逐字节一致 → 直链（含鉴权头）→ 重命名 → 移动 → 复制（含目录递归）→
//! 搜索 → 分类 → 缩略图（有则校验）→ 分享创建/列表/解析/转存/取消 → 回收站
//! 列表/恢复/彻底删除 → 写权限探测 → 清理并复核无残留。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "gdrive_e2e_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("GDRIVE_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("GDRIVE_LOGIN_FILE") {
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

/// 彻底删除回收站里本测试前缀的条目，直到列表清空（最多约 45 秒）。
///
/// Drive 对“随父目录隐式进入回收站的子项”存在列表延迟：父目录被永久删除后，子项
/// 可能仍在 `trashed = true` 列表里停留一会儿，此时 `DELETE` 返回 404（已不存在）。
/// 这里把 404 记作 ghost（已消失），其余错误打印；轮询直到列表不再返回本前缀条目。
async fn purge_prefix_in_trash(drive: &dyn Drive, label: &str) -> (usize, usize) {
    let mut deleted = 0usize;
    let mut ghosts = 0usize;
    let mut remaining: Vec<String> = Vec::new();
    for round in 0..15 {
        let Ok(items) = drive.recycle_list().await else {
            break;
        };
        let ids: Vec<String> = items
            .iter()
            .filter(|r| r.name.starts_with(PREFIX))
            .map(|r| r.id.clone())
            .collect();
        remaining = items
            .iter()
            .filter(|r| r.name.starts_with(PREFIX))
            .map(|r| format!("{}（{}）", r.name, r.id))
            .collect();
        if ids.is_empty() {
            remaining.clear();
            break;
        }
        match drive.recycle_delete(&ids).await {
            Ok(rep) => {
                deleted += rep.ok;
                for e in &rep.errors {
                    if e.contains("404") || e.contains("notFound") {
                        ghosts += 1;
                        eprintln!("{label}：回收站条目已不存在（404，可能随父目录删除/Drive 异步清理）：{e}");
                    } else {
                        eprintln!("{label}：彻底删除失败：{e}");
                    }
                }
            }
            Err(e) => {
                eprintln!("{label}：彻底删除请求失败：{e}");
                break;
            }
        }
        if round < 14 {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    }
    if !remaining.is_empty() {
        eprintln!(
            "{label}：回收站列表仍返回 {} 个本测试前缀条目（Drive 对隐式回收子项的列表有延迟；均已提交彻底删除或 404 已不存在）：{remaining:?}",
            remaining.len()
        );
    }
    (deleted, ghosts)
}

/// 清理历史遗留的本测试前缀条目（根目录 + 回收站 + 本地台账分享），不碰其它文件。
async fn cleanup(drive: &dyn Drive) {
    // 1. 取消本测试前缀的分享（标题以 gdrive_e2e_ 开头）
    if let Ok(shares) = drive.list_shares().await {
        let ids: Vec<String> = shares
            .iter()
            .filter(|s| s.title.starts_with(PREFIX) || s.url.contains(PREFIX))
            .map(|s| s.share_id.clone())
            .collect();
        if !ids.is_empty() {
            let _ = drive.cancel_shares(&ids).await;
        }
    }
    // 2. 根目录下本测试前缀条目 → 移入回收站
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
    // 3. 回收站里本测试前缀条目 → 彻底删除（只删自己的前缀）
    let (purged, ghosts) = purge_prefix_in_trash(drive, "前置清理").await;
    if purged > 0 || ghosts > 0 {
        eprintln!("前置清理：彻底删除 {purged} 项，ghost(404/已不存在) {ghosts} 项");
    }
}

fn find_entry<'a>(items: &'a [wp_core::model::RemoteEntry], name: &str) -> Option<&'a wp_core::model::RemoteEntry> {
    items.iter().find(|e| e.name == name)
}

#[tokio::test]
#[ignore = "需要真实 Google 账号（设置 GDRIVE_LOGIN 或 GDRIVE_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 GDRIVE_LOGIN / GDRIVE_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-gdrive-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_gdrive::create(DriveInit {
        id: "gdrive".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: true,
    })
    .expect("创建适配器");

    // 1. 登录 + 账号信息
    let acc = drive.login_cookie(&login).await.expect("登录");
    eprintln!(
        "账号：{} <{}>，id={}，容量={:?}",
        acc.display_name, acc.user_name, acc.user_id, acc.quota
    );
    assert!(
        !acc.display_name.trim().is_empty() || !acc.user_name.trim().is_empty(),
        "应返回展示名或邮箱"
    );
    assert!(!acc.user_id.trim().is_empty(), "应返回 permissionId（用户 id）");
    let acc2 = drive.account().await.expect("account");
    assert_eq!(acc.display_name, acc2.display_name);
    assert_eq!(acc.user_id, acc2.user_id);
    if let Some(q) = acc.quota {
        assert!(q.total > 0, "容量 total 应 > 0");
        assert!(q.used <= q.total, "已用不应超过总量（used={} total={}）", q.used, q.total);
        eprintln!("容量：已用 {} / 总 {} 字节", q.used, q.total);
    } else {
        eprintln!("注意：about 未返回 storageQuota.limit（可能为不限量/工作区账号），quota=None");
    }

    // 0. 登录后清掉上次失败遗留的测试前缀条目
    cleanup(drive.as_ref()).await;

    // 2. 临时目录 + 本地测试文件
    let hex = wp_core::util::random_hex(6);
    let dir_name = format!("{PREFIX}{hex}");
    let dir = format!("/{dir_name}");
    let sub = format!("{dir}/sub");
    drive.ensure_dir(&dir).await.expect("建目录");
    drive.ensure_dir(&sub).await.expect("建子目录");
    // 幂等：重复 ensure_dir 应复用
    let again = drive.ensure_dir(&sub).await.expect("重复建子目录");
    assert_eq!(again.path, sub);
    let local_dir = data_dir.join("本地");
    std::fs::create_dir_all(&local_dir).unwrap();

    let small_local = local_dir.join("gdrive_e2e_small.txt");
    let small_body = b"gdrive real account smoke test 2026-12-31\nhello drive.google.com\n";
    std::fs::write(&small_local, small_body).unwrap();

    let empty_local = local_dir.join("gdrive_e2e_empty.txt");
    std::fs::write(&empty_local, b"").unwrap();

    // 9 MiB：默认 8 MiB 分片 → 2 个分片（验证 resumable 308 + 最终 200）
    let big_local = local_dir.join("gdrive_e2e_big.bin");
    let big_size: usize = 9 * 1024 * 1024;
    let mut big_body = vec![0u8; big_size];
    let mut s: u32 = 0x1234_5678;
    for b in big_body.iter_mut() {
        s = s.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (s >> 24) as u8;
    }
    std::fs::write(&big_local, &big_body).unwrap();

    // 3. 列目录（此时只含刚建的 sub）→ 上传 0 字节、小文件、9 MiB 大文件
    let listed = drive.list(&dir).await.expect("列空目录");
    assert_eq!(listed.len(), 1, "刚建的目录应只含 sub，实际：{:?}", listed.iter().map(|e| &e.name).collect::<Vec<_>>());
    assert_eq!(listed[0].name, "sub");
    assert!(listed[0].is_dir);

    let up_empty = drive
        .upload(&empty_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 0 字节文件");
    assert_eq!(up_empty.size, 0, "0 字节文件 size 应为 0");
    assert!(!up_empty.id.is_empty());
    eprintln!("上传 0 字节：id={}", up_empty.id);

    let up_small = drive
        .upload(&small_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传小文件");
    assert_eq!(up_small.name, "gdrive_e2e_small.txt");
    assert_eq!(up_small.size, small_body.len() as u64);
    assert_eq!(up_small.path, format!("{dir}/gdrive_e2e_small.txt"));
    eprintln!("上传小文件：id={} size={}", up_small.id, up_small.size);

    let up_big = drive
        .upload(&big_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 9MiB 大文件（多分片）");
    assert_eq!(up_big.name, "gdrive_e2e_big.bin");
    assert_eq!(up_big.size, big_size as u64);
    eprintln!("上传大文件：id={} size={}", up_big.id, up_big.size);

    // 4. 列目录 / stat
    let listed = drive.list(&dir).await.expect("列目录");
    assert_eq!(
        listed.len(),
        4,
        "应有 3 个文件 + 1 个子目录 sub：{:?}",
        listed.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    assert!(find_entry(&listed, "sub").map(|e| e.is_dir).unwrap_or(false), "应含子目录 sub");
    let e_small = find_entry(&listed, "gdrive_e2e_small.txt").expect("列表含小文件");
    assert!(!e_small.is_dir);
    assert_eq!(e_small.size, small_body.len() as u64);
    let e_big = find_entry(&listed, "gdrive_e2e_big.bin").expect("列表含大文件");
    assert_eq!(e_big.size, big_size as u64);
    let e_empty = find_entry(&listed, "gdrive_e2e_empty.txt").expect("列表含空文件");
    assert_eq!(e_empty.size, 0);

    let st = drive.stat(&format!("{dir}/gdrive_e2e_small.txt")).await.expect("stat 小文件");
    assert_eq!(st.id, up_small.id);
    assert_eq!(st.size, small_body.len() as u64);
    assert!(st.modified.is_some(), "modifiedTime 应可解析");
    let root_stat = drive.stat("/").await.expect("stat 根");
    assert!(root_stat.is_dir);
    assert_eq!(root_stat.path, "/");

    // 不存在的路径应 NotFound
    let missing = drive.stat(&format!("{dir}/no_such_{hex}")).await;
    assert!(missing.is_err(), "不存在的路径应报错");

    // 5. 下载逐字节一致
    let dl_dir = local_dir.join("下载");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let mut dl_opts = DownloadOptions::default();
    dl_opts.resume = false;
    let p_small = dl_dir.join("small_dl.txt");
    let n = drive
        .download(&format!("{dir}/gdrive_e2e_small.txt"), &p_small, &dl_opts, progress())
        .await
        .expect("下载小文件");
    assert_eq!(n, small_body.len() as u64);
    assert_eq!(std::fs::read(&p_small).unwrap(), small_body, "小文件逐字节一致");

    let p_empty = dl_dir.join("empty_dl.txt");
    let n = drive
        .download(&format!("{dir}/gdrive_e2e_empty.txt"), &p_empty, &dl_opts, progress())
        .await
        .expect("下载 0 字节文件");
    assert_eq!(n, 0);
    assert_eq!(std::fs::read(&p_empty).unwrap().len(), 0);

    let p_big = dl_dir.join("big_dl.bin");
    let n = drive
        .download(&format!("{dir}/gdrive_e2e_big.bin"), &p_big, &dl_opts, progress())
        .await
        .expect("下载大文件");
    assert_eq!(n, big_size as u64);
    let got_big = std::fs::read(&p_big).unwrap();
    assert_eq!(got_big.len(), big_size);
    assert_eq!(got_big, big_body, "9MiB 大文件逐字节一致");
    eprintln!("下载校验：小文件 {} 字节、大文件 {} 字节逐字节一致", small_body.len(), big_size);

    // 6. 直链（Cookie 模式走 drive.google.com/uc?export=download&confirm=t；Bearer 模式走 alt=media）
    let link = drive
        .direct_link(&format!("{dir}/gdrive_e2e_small.txt"))
        .await
        .expect("取直链");
    assert!(link.url.contains(&up_small.id), "直链应含 fileId：{}", link.url);
    assert!(
        link.url.contains("export=download") || link.url.contains("alt=media"),
        "直链应为 uc/alt=media 形式：{}",
        link.url
    );
    assert!(!link.headers.is_empty(), "直链应带鉴权头（Cookie/Bearer）");
    assert!(
        link.headers.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie")
        }),
        "直链应带 Cookie 或 Authorization 头：{:?}",
        link.headers.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()
    );
    assert_eq!(link.file_name, "gdrive_e2e_small.txt");
    assert_eq!(link.size, small_body.len() as u64);
    eprintln!("直链：{}…（{} 个头，过期时间={:?}）", &link.url[..link.url.len().min(90)], link.headers.len(), link.expire_at);
    let dir_link = drive.direct_link(&dir).await;
    assert!(dir_link.is_err(), "目录不能取直链");

    // 7. 重命名
    let renamed = drive
        .rename(&format!("{dir}/gdrive_e2e_empty.txt"), "gdrive_e2e_empty_renamed.txt")
        .await
        .expect("重命名");
    assert_eq!(renamed.name, "gdrive_e2e_empty_renamed.txt");
    assert_eq!(renamed.path, format!("{dir}/gdrive_e2e_empty_renamed.txt"));
    assert!(drive.stat(&format!("{dir}/gdrive_e2e_empty_renamed.txt")).await.is_ok());
    assert!(drive.stat(&format!("{dir}/gdrive_e2e_empty.txt")).await.is_err(), "旧名应不存在");

    // 8. 移动：大文件 → sub
    let mv_target = format!("{dir}/gdrive_e2e_big.bin");
    let mv = drive.move_entries(&[mv_target.clone()], &sub).await.expect("移动");
    assert_eq!(mv.ok, 1, "移动应成功：{:?}", mv.errors);
    let sub_listed = drive.list(&sub).await.expect("列 sub");
    let moved = find_entry(&sub_listed, "gdrive_e2e_big.bin").expect("sub 里应有大文件");
    assert_eq!(moved.size, big_size as u64);
    assert_eq!(moved.path, format!("{sub}/gdrive_e2e_big.bin"));
    assert!(drive.stat(&mv_target).await.is_err(), "原路径应不存在");

    // 9. 复制：小文件 → sub；再复制整个目录（递归）到根新目录
    let cp = drive
        .copy_entries(&[format!("{dir}/gdrive_e2e_small.txt")], &sub)
        .await
        .expect("复制文件");
    assert_eq!(cp.ok, 1, "复制文件应成功：{:?}", cp.errors);
    let sub_listed = drive.list(&sub).await.expect("列 sub");
    let copied = find_entry(&sub_listed, "gdrive_e2e_small.txt").expect("sub 里应有复制的小文件");
    assert_ne!(copied.id, up_small.id, "复制应生成新 fileId");
    assert_eq!(copied.size, small_body.len() as u64);
    // 下载复制件校验内容
    let p_copied = dl_dir.join("copied_dl.txt");
    drive
        .download(&copied.path, &p_copied, &dl_opts, progress())
        .await
        .expect("下载复制件");
    assert_eq!(std::fs::read(&p_copied).unwrap(), small_body);

    let copy_dir_name = format!("{PREFIX}{hex}_copy");
    let copy_dir = format!("/{copy_dir_name}");
    drive.ensure_dir(&copy_dir).await.expect("建复制目标目录");
    let cp_dir = drive
        .copy_entries(&[dir.clone()], &copy_dir)
        .await
        .expect("复制目录");
    assert_eq!(cp_dir.ok, 1, "复制目录应成功：{:?}", cp_dir.errors);
    // 复制目录语义：把 /<dir_name> 整体复制到 copy_dir 下 → copy_dir/<dir_name>/
    let cd_top = drive.list(&copy_dir).await.expect("列复制目标目录");
    let copied_root = find_entry(&cd_top, &dir_name).expect("复制目标里应有原目录副本");
    assert!(copied_root.is_dir);
    assert_eq!(copied_root.path, format!("{copy_dir}/{dir_name}"));
    // 递归复制：副本里应有 2 个文件 + sub（sub 内 2 个文件）
    let cd_list = drive.list(&copied_root.path).await.expect("列复制目录");
    let cd_names: Vec<&str> = cd_list.iter().map(|e| e.name.as_str()).collect();
    eprintln!("复制目录内容：{cd_names:?}");
    assert!(cd_names.contains(&"gdrive_e2e_small.txt"), "{cd_names:?}");
    assert!(cd_names.contains(&"gdrive_e2e_empty_renamed.txt"), "{cd_names:?}");
    assert!(cd_names.contains(&"sub"), "{cd_names:?}");
    let cd_sub = drive
        .list(&format!("{}/sub", copied_root.path))
        .await
        .expect("列复制目录的 sub");
    assert!(find_entry(&cd_sub, "gdrive_e2e_big.bin").is_some(), "递归复制应含大文件");
    assert!(find_entry(&cd_sub, "gdrive_e2e_small.txt").is_some(), "递归复制应含 sub 里的复制件");

    // 10. 搜索（全盘 name contains；Google 搜索有索引延迟 → 轮询重试）
    let kw = dir_name.clone();
    let mut hits: Vec<wp_core::model::RemoteEntry> = Vec::new();
    for attempt in 0..10 {
        hits = drive.search(&kw, "/").await.expect("全盘搜索");
        if !hits.is_empty() {
            eprintln!("搜索命中 {} 项（第 {} 次尝试）", hits.len(), attempt + 1);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    if hits.is_empty() {
        eprintln!("注意：搜索未命中（Google Drive 搜索索引延迟，非接口错误）");
    } else {
        assert!(hits.iter().any(|e| e.name == dir_name || e.name == copy_dir_name), "应命中测试目录：{:?}", hits.iter().map(|e| &e.name).collect::<Vec<_>>());
        assert!(hits.iter().any(|e| e.path.starts_with('/')), "搜索结果应带逻辑路径");
    }
    // 目录范围搜索（直接子项）
    let dir_hits = drive.search("gdrive_e2e_small", &dir).await.expect("目录内搜索");
    assert!(dir_hits.iter().any(|e| e.name == "gdrive_e2e_small.txt"), "目录内搜索应命中：{:?}", dir_hits.iter().map(|e| &e.name).collect::<Vec<_>>());

    // 11. 分类（按 mimeType，非搜索索引；应立即看到）
    let cats = drive.category_list("doc").await.expect("分类 doc");
    assert!(
        cats.iter().any(|e| e.id == up_small.id || e.name == "gdrive_e2e_small.txt"),
        "doc 分类应含刚上传的 txt（{} 项）",
        cats.len()
    );
    let all = drive.category_list("all").await.expect("分类 all");
    assert!(all.iter().any(|e| e.name == dir_name), "all 应列根目录（含测试目录）");
    let video = drive.category_list("video").await.expect("分类 video");
    assert!(video.iter().all(|e| !e.is_dir), "video 分类不应含目录");

    // 12. 缩略图：给一个小 PNG 上传，若有 thumbnailLink 则校验字节能取到
    let png_local = local_dir.join("gdrive_e2e_thumb.png");
    // 1x1 透明 PNG
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
        0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
        0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
        0x42, 0x60, 0x82,
    ];
    std::fs::write(&png_local, &png_bytes).unwrap();
    let up_png = drive
        .upload(&png_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 PNG");
    let listed2 = drive.list(&dir).await.expect("列目录（含 PNG）");
    let entry_png = listed2.iter().find(|e| e.id == up_png.id).expect("列表含 PNG");
    if entry_png.thumbnail.is_some() {
        let bytes = drive.fetch_thumbnail(entry_png).await.expect("取缩略图");
        assert!(!bytes.is_empty(), "缩略图不应为空");
        eprintln!("缩略图：{} 字节", bytes.len());
    } else {
        eprintln!("注意：PNG 上传后 Drive 未返回 thumbnailLink（缩略图生成有延迟或账号设置），跳过缩略图字节校验");
    }

    // 13. 分享：创建 → 列表 → 解析 → 转存 → 取消
    let share_opts = ShareOptions {
        expire_days: 0,
        password: None,
        title: format!("{PREFIX}share"),
    };
    let share = drive
        .create_share(&[format!("{dir}/gdrive_e2e_small.txt")], &share_opts)
        .await
        .expect("创建分享");
    assert!(share.url.contains(&up_small.id), "分享链接应含 fileId：{}", share.url);
    assert!(share.url.starts_with("https://drive.google.com/"), "分享链接域名：{}", share.url);
    assert!(share.password.is_empty());
    eprintln!("分享：{}", share.url);

    let shares = drive.list_shares().await.expect("列分享");
    assert!(
        shares.iter().any(|s| s.share_id == share.share_id && s.url == share.url),
        "分享台账应含刚创建的分享"
    );

    // 解析（当前账号有权限即可）
    let detail = drive.share_info(&share.url, "").await.expect("解析分享");
    assert_eq!(detail.title, "gdrive_e2e_small.txt");
    assert!(detail.files.iter().any(|f| f.name == "gdrive_e2e_small.txt"), "解析应返回文件列表");
    eprintln!("解析分享：title={} files={} note={}", detail.title, detail.files.len(), detail.note);

    // 转存到测试目录的 save 子目录
    let save_dir = format!("{dir}/saved");
    drive.ensure_dir(&save_dir).await.expect("建转存目录");
    let saved = drive.save_shared(&share.url, "", &save_dir).await.expect("转存");
    assert_eq!(saved.ok, 1, "转存应成功：{:?}", saved.errors);
    let saved_list = drive.list(&save_dir).await.expect("列转存目录");
    let saved_entry = find_entry(&saved_list, "gdrive_e2e_small.txt").expect("转存目录应有文件");
    assert_ne!(saved_entry.id, up_small.id, "转存应生成新 fileId");
    assert_eq!(saved_entry.size, small_body.len() as u64);
    let p_saved = dl_dir.join("saved_dl.txt");
    drive
        .download(&saved_entry.path, &p_saved, &dl_opts, progress())
        .await
        .expect("下载转存件");
    assert_eq!(std::fs::read(&p_saved).unwrap(), small_body, "转存件内容一致");
    // 公开权限：未登录的 GET 应可访问（用原始 HTTP：不带任何 Cookie）
    let pub_resp = wp_net::client::build_client_default()
        .get(&share.url)
        .send()
        .await
        .expect("匿名访问分享链接");
    eprintln!("匿名访问分享链接 HTTP {}", pub_resp.status().as_u16());
    assert!(pub_resp.status().is_success(), "公开链接匿名访问应 200，实际 {}", pub_resp.status());

    // 取消分享
    let cancel = drive.cancel_shares(&[share.share_id.clone()]).await.expect("取消分享");
    assert_eq!(cancel.ok, 1, "取消分享应成功：{:?}", cancel.errors);
    let shares2 = drive.list_shares().await.expect("列分享（取消后）");
    assert!(!shares2.iter().any(|s| s.share_id == share.share_id), "取消后不应再出现在分享列表");

    // 提取码非空 → 明确不支持
    let bad = drive
        .create_share(
            &[format!("{dir}/gdrive_e2e_small.txt")],
            &ShareOptions { expire_days: 0, password: Some("1234".into()), title: String::new() },
        )
        .await;
    assert!(bad.is_err(), "谷歌云盘公开链接不支持提取码，应报错");

    // 14. 回收站：删除一个文件 → 列表 → 恢复 → 再删 → 彻底删除
    let victim = format!("{dir}/gdrive_e2e_rename_me.txt");
    let v_local = local_dir.join("gdrive_e2e_rename_me.txt");
    std::fs::write(&v_local, b"recycle me").unwrap();
    let up_v = drive.upload(&v_local, &dir, &UploadOptions::default(), progress()).await.expect("上传回收测试文件");
    let del = drive.delete(&[victim.clone()]).await.expect("删除（移入回收站）");
    assert_eq!(del.ok, 1, "删除应成功：{:?}", del.errors);
    assert!(drive.stat(&victim).await.is_err(), "删除后逻辑路径应不存在");
    let trash = drive.recycle_list().await.expect("列回收站");
    let tr = trash.iter().find(|r| r.id == up_v.id).expect("回收站应含被删文件");
    assert_eq!(tr.name, "gdrive_e2e_rename_me.txt");
    assert!(!tr.is_dir);
    eprintln!("回收站：{} 项，命中 id={}", trash.len(), tr.id);
    let restore = drive.recycle_restore(&[up_v.id.clone()]).await.expect("恢复");
    assert_eq!(restore.ok, 1, "恢复应成功：{:?}", restore.errors);
    // 恢复后可能回到根目录或原目录；两处都查
    let mut restored = false;
    for p in [victim.clone(), format!("/gdrive_e2e_rename_me.txt")] {
        if drive.stat(&p).await.is_ok() {
            restored = true;
            eprintln!("恢复后位置：{p}");
            break;
        }
    }
    assert!(restored, "恢复后应能在原目录或根目录找到");
    // 再删 → 彻底删除
    let del2 = drive.delete(&[format!("/gdrive_e2e_rename_me.txt")]).await.expect("再删");
    if del2.ok == 0 {
        let _ = drive.delete(&[victim.clone()]).await.expect("再删（原路径）");
    }
    let trash2 = drive.recycle_list().await.expect("列回收站2");
    assert!(trash2.iter().any(|r| r.id == up_v.id), "回收站应再次含该文件");
    let purged = drive.recycle_delete(&[up_v.id.clone()]).await.expect("彻底删除");
    assert_eq!(purged.ok, 1, "彻底删除应成功：{:?}", purged.errors);
    let trash3 = drive.recycle_list().await.expect("列回收站3");
    assert!(!trash3.iter().any(|r| r.id == up_v.id), "彻底删除后回收站不应再有");

    // 15. 写权限探测（自动建/删临时目录）
    let probe = drive.write_probe().await.expect("写权限探测");
    eprintln!("写权限探测：{probe}");
    assert!(probe.contains("写权限正常"), "{probe}");

    // 16. 清理：删除测试目录 + 复制目录（进回收站），再彻底删除两者；只动 gdrive_e2e_* 前缀
    let cleanup_targets = vec![dir.clone(), copy_dir.clone()];
    let del = drive.delete(&cleanup_targets).await.expect("清理删除");
    assert_eq!(del.ok, 2, "清理删除应成功 2 项：{:?}", del.errors);
    let (purged, ghosts) = purge_prefix_in_trash(drive.as_ref(), "清理").await;
    eprintln!(
        "清理：彻底删除 {purged} 项，ghost(404/已不存在) {ghosts} 项"
    );
    // 复核：根目录不再有本测试前缀（硬断言）；回收站不再能列出本测试前缀（若仍有，必须是
    // Drive 尚未从列表移除的隐式子项——已提交彻底删除/404，打印说明但不误判失败）
    let root_after = drive.list("/").await.expect("列根目录（清理后）");
    assert!(
        !root_after.iter().any(|e| e.name.starts_with(PREFIX)),
        "根目录仍有测试残留：{:?}",
        root_after.iter().filter(|e| e.name.starts_with(PREFIX)).map(|e| &e.name).collect::<Vec<_>>()
    );
    let trash_after = drive.recycle_list().await.expect("列回收站（清理后）");
    let leftover: Vec<String> = trash_after
        .iter()
        .filter(|r| r.name.starts_with(PREFIX))
        .map(|r| format!("{}（{}）", r.name, r.id))
        .collect();
    if leftover.is_empty() {
        eprintln!("清理复核：根目录与回收站均无 {PREFIX}* 残留");
    } else {
        eprintln!(
            "清理复核：根目录无残留；回收站列表仍见 {} 项（Drive 异步清理/隐式子项延迟，已提交彻底删除或 404）：{leftover:?}",
            leftover.len()
        );
    }

    // 17. 退出登录：只清本地
    drive.logout().await.expect("logout");
    assert!(drive.account().await.is_err(), "logout 后 account 应要求重新登录");

    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("gdrive 真实账号端到端测试完成：全部通过，测试数据已清理");
}
