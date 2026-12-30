//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实 UC 网盘账号）。
//!
//! 运行方式：
//!
//! ```bash
//! UC_LOGIN_FILE=/path/to/uc_cookie.txt cargo test -p wp-drive-uc --test real_account -- --ignored --nocapture
//! ```
//!
//! `UC_LOGIN_FILE` 指向一份 Cookie 文本（如从浏览器复制的整行 Cookie）；也可直接设
//! `UC_LOGIN` 为整段 Cookie。最小必需字段是 `__puus`（`__kps/__kp/__uid` 建议一起带）。
//!
//! 测试只创建 `uc_e2e_*` 前缀的临时目录/文件/分享，结束时清理（含回收站里的本前缀条目）；
//! **不会**清空回收站其它条目、不会删除/修改已有真实文件、不会取消别人的分享。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "uc_e2e_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("UC_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("UC_LOGIN_FILE") {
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

fn rand_bytes(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i.wrapping_mul(31).wrapping_add(seed as usize) % 251) as u8)
        .collect()
}

fn local_tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wp-uc-e2e-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir.join(name)
}

/// 清理历史遗留的本测试前缀条目（根目录 + 回收站 + 分享），不碰其它文件。
async fn cleanup(drive: &dyn Drive) {
    // 取消上次失败遗留的测试分享（标题含 uc_e2e_）
    if let Ok(shares) = drive.list_shares().await {
        let ids: Vec<String> = shares
            .iter()
            .filter(|s| s.title.contains(PREFIX) || s.url.contains(PREFIX))
            .map(|s| s.share_id.clone())
            .collect();
        if !ids.is_empty() {
            match drive.cancel_shares(&ids).await {
                Ok(r) => eprintln!("清理旧分享：{}", r.summary()),
                Err(e) => eprintln!("清理旧分享失败：{e}"),
            }
        }
    }
    if let Ok(root) = drive.list("/").await {
        let paths: Vec<String> = root
            .iter()
            .filter(|e| e.name.starts_with(PREFIX))
            .map(|e| e.path.clone())
            .collect();
        if !paths.is_empty() {
            match drive.delete(&paths).await {
                Ok(r) => eprintln!("清理根目录旧测试条目：{}", r.summary()),
                Err(e) => eprintln!("清理根目录旧测试条目失败：{e}"),
            }
        }
    }
    // UC 回收站恢复会把条目放到 `/文件恢复/<YYYYMMDD>/`（不是原路径）；清理其中的本前缀条目。
    cleanup_restored_folder(drive).await;
    // 最后清理回收站里的本前缀条目（含刚从 /文件恢复 删进来的）。
    for _ in 0..3 {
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
        match drive.recycle_delete(&ids).await {
            Ok(r) => eprintln!("清理回收站旧测试条目：{}", r.summary()),
            Err(e) => {
                eprintln!("清理回收站旧测试条目失败：{e}");
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    // 清掉恢复流程产生的系统目录回收站记录（`文件恢复` / `YYYYMMDD` 空日期目录）。
    purge_restore_artifacts(drive).await;
}

/// 清理 `/文件恢复/<日期>/` 下以 `uc_e2e_` 开头的条目（只删自己的前缀）。
async fn cleanup_restored_folder(drive: &dyn Drive) {
    let Ok(restore_root) = drive.stat("/文件恢复").await else {
        return;
    };
    if !restore_root.is_dir {
        return;
    }
    let Ok(days) = drive.list("/文件恢复").await else {
        return;
    };
    for day in days {
        if !day.is_dir {
            continue;
        }
        let Ok(entries) = drive.list(&day.path).await else {
            continue;
        };
        let victims: Vec<String> = entries
            .iter()
            .filter(|e| e.name.starts_with(PREFIX))
            .map(|e| e.path.clone())
            .collect();
        if victims.is_empty() {
            // 空日期目录（上次恢复留下的）也清掉；非空（有用户其它恢复文件）则保留。
            if entries.is_empty() {
                let _ = drive.delete(std::slice::from_ref(&day.path)).await;
            }
            continue;
        }
        match drive.delete(&victims).await {
            Ok(r) => eprintln!("清理 /文件恢复/{} 旧测试条目：{}", day.name, r.summary()),
            Err(e) => eprintln!("清理 /文件恢复/{} 失败：{e}", day.name),
        }
        // 日期目录为空时（只可能是我们恢复的条目）尝试删除；非空则保留。
        if let Ok(rest) = drive.list(&day.path).await {
            if rest.is_empty() {
                let _ = drive.delete(&[day.path.clone()]).await;
            }
        }
    }
    if let Ok(rest) = drive.list("/文件恢复").await {
        if rest.is_empty() {
            let _ = drive.delete(&["/文件恢复".to_string()]).await;
        }
    }
}

/// 恢复流程的副产物（空 `文件恢复` / `YYYYMMDD` 目录）被 `delete` 送进回收站后，
/// 这里把对应回收站记录彻底删除，避免测试留下非 `uc_e2e_` 前缀的残留。
async fn purge_restore_artifacts(drive: &dyn Drive) {
    for _ in 0..3 {
        let Ok(items) = drive.recycle_list().await else {
            break;
        };
        let ids: Vec<String> = items
            .iter()
            .filter(|r| {
                r.name == "文件恢复"
                    || (r.name.len() == 8 && r.name.chars().all(|c| c.is_ascii_digit()))
            })
            .map(|r| r.id.clone())
            .collect();
        if ids.is_empty() {
            break;
        }
        if drive.recycle_delete(&ids).await.is_err() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
}

#[tokio::test]
#[ignore = "需要真实 UC 网盘账号（设置 UC_LOGIN 或 UC_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 UC_LOGIN / UC_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-uc-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_uc::create(DriveInit {
        id: "uc".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建适配器");

    // ── 1. 登录 + 账号信息 ─────────────────────────────────────────────
    let acc = drive.login_cookie(&login).await.expect("登录");
    cleanup(drive.as_ref()).await;
    eprintln!(
        "账号：{}（{}），uid={}，vip={:?}，容量={:?}",
        acc.display_name, acc.user_name, acc.user_id, acc.vip, acc.quota
    );
    assert!(
        !acc.display_name.trim().is_empty(),
        "登录后应返回展示名（nickname）"
    );
    assert!(!acc.user_id.trim().is_empty(), "登录后应返回 user_id/uid");
    let acc2 = drive.account().await.expect("account");
    assert_eq!(acc.display_name, acc2.display_name);
    assert_eq!(acc.user_id, acc2.user_id);
    let quota = acc.quota.expect("member 应返回容量");
    assert!(quota.total > 0, "容量 total 应 > 0");
    assert!(quota.used <= quota.total, "已用不应超过总量");
    assert_eq!(
        quota.free,
        quota.total.saturating_sub(quota.used),
        "free 应为 total-used"
    );
    let _ = acc2.user_name;

    // ── 2. 根目录 / 列目录 / stat ─────────────────────────────────────
    let root_entry = drive.stat("/").await.expect("stat /");
    assert!(root_entry.is_dir);
    let root = drive.list("/").await.expect("list /");
    eprintln!("根目录条目数：{}", root.len());

    // ── 3. 临时目录（递归建目录） ─────────────────────────────────────
    let hex = wp_core::util::random_hex(6);
    let dir_name = format!("{PREFIX}{hex}");
    let dir = format!("/{dir_name}");
    let sub = format!("{dir}/sub");
    let mk = drive.ensure_dir(&sub).await.expect("ensure_dir 递归建目录");
    assert!(mk.is_dir);
    assert_eq!(mk.path, sub, "ensure_dir 返回路径应为规范化逻辑路径");
    let st = drive.stat(&dir).await.expect("stat 测试目录");
    assert!(st.is_dir, "测试目录应为目录");
    let listed = drive.list(&sub).await.expect("list 子目录");
    assert!(listed.is_empty(), "新建子目录应为空");

    // ── 4. 小文件上传 → 直链 → 下载逐字节校验 ─────────────────────────
    let small_bytes = rand_bytes(3731, 7);
    let small_local = local_tmp("uc_e2e_small.bin");
    std::fs::write(&small_local, &small_bytes).unwrap();
    let up_small = drive
        .upload(
            &small_local,
            &dir,
            &UploadOptions::default(),
            progress(),
        )
        .await
        .expect("上传小文件");
    assert_eq!(up_small.name, "uc_e2e_small.bin");
    assert!(!up_small.is_dir);
    assert_eq!(up_small.size, small_bytes.len() as u64);
    let small_path = up_small.path.clone();

    let link = drive.direct_link(&small_path).await.expect("取直链");
    assert!(link.url.starts_with("http"), "直链应是绝对 URL：{}", link.url);
    assert!(!link.headers.is_empty(), "直链应带必要请求头（Cookie/Referer/UA）");
    eprintln!("直链 host={:?}", url_host(&link.url));

    let small_dl = local_tmp("uc_e2e_small_dl.bin");
    let n = drive
        .download(
            &small_path,
            &small_dl,
            &DownloadOptions::default(),
            progress(),
        )
        .await
        .expect("下载小文件");
    assert_eq!(n, small_bytes.len() as u64);
    assert_eq!(
        std::fs::read(&small_dl).unwrap(),
        small_bytes,
        "小文件下载必须逐字节一致"
    );

    // ── 5. 大文件（>5MiB）多分片上传 → 下载校验 ───────────────────────
    let big_len = 5 * 1024 * 1024 + 12_345;
    let big_bytes = rand_bytes(big_len, 19);
    let big_local = local_tmp("uc_e2e_big.bin");
    std::fs::write(&big_local, &big_bytes).unwrap();
    let up_big = drive
        .upload(&big_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传大文件（多分片）");
    assert_eq!(up_big.size, big_len as u64);
    let big_dl = local_tmp("uc_e2e_big_dl.bin");
    let n = drive
        .download(
            &up_big.path,
            &big_dl,
            &DownloadOptions::default(),
            progress(),
        )
        .await
        .expect("下载大文件");
    assert_eq!(n, big_len as u64);
    assert_eq!(
        std::fs::read(&big_dl).unwrap(),
        big_bytes,
        "大文件下载必须逐字节一致"
    );

    // ── 6. 重命名 ─────────────────────────────────────────────────────
    let renamed = drive
        .rename(&small_path, "uc_e2e_renamed.bin")
        .await
        .expect("重命名");
    assert_eq!(renamed.name, "uc_e2e_renamed.bin");
    assert_eq!(renamed.path, format!("{dir}/uc_e2e_renamed.bin"));
    let small_path = renamed.path.clone();
    let entries = drive.list(&dir).await.expect("list 测试目录");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"uc_e2e_renamed.bin"), "重命名后列表应见新名字：{names:?}");
    assert!(!names.contains(&"uc_e2e_small.bin"), "旧名字不应仍在：{names:?}");

    // ── 7. 移动（文件 → 子目录） ──────────────────────────────────────
    let mv = drive.move_entries(&[small_path.clone()], &sub).await.expect("移动");
    assert!(mv.is_ok(), "移动应成功：{}", mv.summary());
    let moved_path = format!("{sub}/uc_e2e_renamed.bin");
    let moved = drive.stat(&moved_path).await.expect("stat 移动后文件");
    assert_eq!(moved.name, "uc_e2e_renamed.bin");
    // 适配器路径缓存 TTL=10 秒：移动后立刻 stat 旧路径可能命中缓存，需等缓存过期后再确认。
    assert!(
        wait_gone(drive.as_ref(), &small_path, 3).await,
        "原路径应已不存在（移动后旧路径仍可 stat）"
    );

    // ── 8. 复制（同系 file/copy；网页端未暴露，服务端可能不支持） ────────
    match drive.copy_entries(&[moved_path.clone()], &dir).await {
        Ok(rep) if rep.is_ok() => {
            let copied = drive.stat(&format!("{dir}/uc_e2e_renamed.bin")).await;
            eprintln!("复制：{}（copied={:?}）", rep.summary(), copied.is_ok());
            if let Ok(c) = copied {
                let _ = drive.delete(&[c.path]).await;
            }
        }
        Ok(rep) => {
            eprintln!("复制未成功（{}）：可用性未在真机验证通过", rep.summary());
        }
        Err(e) => {
            eprintln!("复制返回错误（非致命，按实际能力记录）：{e}");
        }
    }

    // ── 9. 搜索 ───────────────────────────────────────────────────────
    let found = drive.search("uc_e2e_big", "/").await.expect("搜索");
    eprintln!("搜索命中：{} 项", found.len());
    assert!(
        found.iter().any(|e| e.name.contains("uc_e2e_big")),
        "搜索应命中本次上传的 uc_e2e_big.bin：{found:?}"
    );

    // ── 10. 分类浏览（video 至少应成功返回；不要求有内容） ──────────────
    let videos = drive.category_list("video").await.expect("分类 video");
    eprintln!("分类 video 条目数：{}", videos.len());
    let _ = drive.category_list("doc").await;
    let _ = drive.category_list("image").await;
    let _ = drive.category_list("audio").await;
    let _ = drive.category_list("bt").await;
    // 不支持的分类应给出明确 Unsupported。
    assert!(drive.category_list("app").await.is_err());

    // ── 11. 分享：创建 → 列表 → 详情 → 取消 ───────────────────────────
    let share = drive
        .create_share(
            &[moved_path.clone()],
            &ShareOptions {
                expire_days: 7,
                password: Some("abcd".into()),
                title: format!("{PREFIX}share"),
            },
        )
        .await
        .expect("创建分享");
    eprintln!(
        "分享：id={} url={} pwd={} title={}",
        share.share_id, share.url, share.password, share.title
    );
    assert!(!share.share_id.is_empty());
    assert!(
        share.url.starts_with("https://drive.uc.cn/s/"),
        "分享 URL 应为 drive.uc.cn/s/<pwd_id>：{}",
        share.url
    );
    assert_eq!(share.password, "abcd", "私密分享应返回提取码");
    let shares = drive.list_shares().await.expect("我的分享列表");
    assert!(
        shares.iter().any(|s| s.share_id == share.share_id),
        "我的分享应包含刚创建的分享"
    );
    let detail = drive.share_info(&share.url, "abcd").await.expect("解析分享");
    eprintln!("分享详情：title={:?} files={} note={:?}", detail.title, detail.files.len(), detail.note);
    assert!(!detail.files.is_empty(), "分享详情应列出文件");
    assert!(detail.files.iter().any(|f| f.name == "uc_e2e_renamed.bin"));

    let cancel = drive.cancel_shares(&[share.share_id.clone()]).await.expect("取消分享");
    assert!(cancel.is_ok(), "取消分享应成功：{}", cancel.summary());
    let shares_after = drive.list_shares().await.expect("我的分享列表(取消后)");
    assert!(
        !shares_after.iter().any(|s| s.share_id == share.share_id),
        "取消后我的分享不应再包含该分享"
    );

    // ── 12. 回收站：删除 → 列表 → 恢复 → 再删 → 彻底删除 ────────────────
    let del = drive.delete(&[dir.clone()]).await.expect("删除测试目录");
    assert!(del.is_ok(), "删除应进回收站：{}", del.summary());
    assert!(
        wait_gone(drive.as_ref(), &dir, 3).await,
        "删除后路径应不可见"
    );
    let rec = drive.recycle_list().await.expect("回收站列表");
    let mine = rec
        .iter()
        .find(|r| r.name == dir_name)
        .cloned()
        .unwrap_or_else(|| panic!("回收站应出现 {dir_name}；当前：{:?}", rec.iter().map(|r| &r.name).collect::<Vec<_>>()));
    eprintln!("回收站条目：id={} name={} size={} dir={}", mine.id, mine.name, mine.size, mine.is_dir);
    let restored = drive.recycle_restore(&[mine.id.clone()]).await.expect("恢复");
    assert!(restored.is_ok(), "恢复应成功：{}", restored.summary());
    // UC 的「恢复」不是放回原路径，而是放到 `/文件恢复/<YYYYMMDD>/<name>`；
    // 先轮询确认该 record 已离开回收站，再在 /文件恢复 下定位恢复出来的目录。
    let mut gone_from_recycle = false;
    for _ in 0..20 {
        if let Ok(now) = drive.recycle_list().await {
            if !now.iter().any(|r| r.id == mine.id) {
                gone_from_recycle = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    assert!(gone_from_recycle, "恢复后该 record 应离开回收站");
    let restored_path = find_restored_path(drive.as_ref(), &dir_name).await;
    eprintln!("恢复后条目位置：{:?}", restored_path);
    let restored_path = restored_path.unwrap_or_else(|| {
        panic!(
            "恢复后应在 /文件恢复/<日期>/{dir_name} 找到该目录（UC 恢复语义）"
        )
    });
    assert!(
        restored_path.starts_with("/文件恢复/") || restored_path == dir,
        "恢复位置应为 /文件恢复/<日期>/ 或原路径：{restored_path}"
    );
    let back = drive.stat(&restored_path).await.expect("恢复后 stat");
    assert!(back.is_dir, "恢复后目录应存在");
    let entries_back = drive.list(&restored_path).await.expect("恢复后 list");
    eprintln!("恢复后测试目录条目数：{}", entries_back.len());
    assert!(
        entries_back.iter().any(|e| e.name == "uc_e2e_big.bin"),
        "恢复后的目录应包含测试文件：{:?}",
        entries_back.iter().map(|e| &e.name).collect::<Vec<_>>()
    );

    // 再删除恢复出来的目录 → 进回收站 → 彻底删除。
    let del2 = drive.delete(&[restored_path.clone()]).await.expect("再次删除");
    assert!(del2.is_ok());
    // 删除/回收站列表均有秒级可见性延迟：轮询找到新 record。
    let mut mine2 = None;
    for _ in 0..20 {
        if let Ok(rec2) = drive.recycle_list().await {
            mine2 = rec2
                .iter()
                .find(|r| r.name == dir_name && r.id != mine.id)
                .or_else(|| rec2.iter().find(|r| r.name == dir_name))
                .cloned();
            if mine2.is_some() {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    if let Some(m) = mine2 {
        let removed = drive.recycle_delete(&[m.id.clone()]).await.expect("彻底删除");
        eprintln!("彻底删除：{}", removed.summary());
        let mut gone = false;
        for _ in 0..20 {
            if let Ok(rec3) = drive.recycle_list().await {
                if !rec3.iter().any(|r| r.id == m.id) {
                    gone = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        assert!(gone, "彻底删除后回收站不应再有该 record_id");
    } else {
        eprintln!("警告：再次删除后未在回收站找到 {dir_name}（可能列表延迟），跳过彻底删除断言");
    }

    // ── 13. 收尾清理（只清 uc_e2e_*） ─────────────────────────────────
    cleanup(drive.as_ref()).await;
    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("UC E2E 完成（测试数据已清理）");
}

fn url_host(u: &str) -> String {
    u.split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or("")
        .to_string()
}

/// 在 `/文件恢复/<日期>/` 下查找恢复出来的 `dir_name`（也兼容恢复回原路径的情况）。
async fn find_restored_path(drive: &dyn Drive, dir_name: &str) -> Option<String> {
    // 恢复后目录有秒级可见性延迟；路径/目录缓存 TTL=10 秒，每次未命中后等 11 秒再查。
    for attempt in 0..4 {
        let original = format!("/{dir_name}");
        if drive.stat(&original).await.is_ok() {
            return Some(original);
        }
        if let Ok(days) = drive.list("/文件恢复").await {
            for day in days {
                if !day.is_dir {
                    continue;
                }
                if let Ok(entries) = drive.list(&day.path).await {
                    if let Some(e) = entries.iter().find(|e| e.name == dir_name) {
                        return Some(e.path.clone());
                    }
                }
            }
        }
        if attempt < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(11_000)).await;
        }
    }
    None
}

/// 等某路径真正消失：适配器路径缓存 TTL=10 秒，若首次 stat 仍命中缓存则等 11 秒再查。
async fn wait_gone(drive: &dyn Drive, path: &str, attempts: u32) -> bool {
    for attempt in 0..attempts.max(1) {
        if drive.stat(path).await.is_err() {
            return true;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(std::time::Duration::from_millis(11_000)).await;
        }
    }
    false
}
