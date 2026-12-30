//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实 PikPak 账号）。
//!
//! 运行方式：
//!
//! ```bash
//! PIKPAK_LOGIN_FILE=/tmp/pikpak_login.json cargo test -p wp-drive-pikpak --test real_account -- --ignored --nocapture
//! ```
//!
//! `PIKPAK_LOGIN_FILE` 指向浏览器登录回传 JSON（`{"credentials": {...}, "deviceid": "..."}`）、
//! localStorage 里的 `credentials_YUMx5nI8ZU8Ap8pm` 整段 JSON，或 `access_token=…; …` 键值文本；
//! 也可以直接设 `PIKPAK_LOGIN` 为整段 JSON / access_token。
//!
//! 测试只创建 `pikpak_e2e_*` 前缀的临时目录/文件/分享，结束时清理（进回收站 → 彻底删除），
//! **不会清空回收站里其它条目，也不会动已有真实文件**。
//!
//! 覆盖项（真机验证点见 `docs/PikPak适配器.md`）：account / list / stat / ensure_dir /
//! upload(小文件 + 0 字节) / download(逐字节) / direct_link(Range) / search / category /
//! rename / copy / move / share(创建/列表/解析/取消；同账号转存被拒) / recycle(列/恢复/彻底删) /
//! write_probe。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, ProgressFn, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "pikpak_e2e_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("PIKPAK_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("PIKPAK_LOGIN_FILE") {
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

fn progress() -> ProgressFn {
    Box::new(|_, _| true)
}

/// 清理历史遗留的本测试前缀条目（根目录 + 回收站 + 分享），不碰其它文件。
async fn cleanup(drive: &dyn Drive) {
    // 1) 取消本测试前缀的分享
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
    // 2) 根目录本测试前缀条目 → 移入回收站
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
    // 3) 回收站里本测试前缀条目 → 彻底删除（等待服务端同步，最多 ~12 秒）
    for attempt in 0..8 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
        if let Ok(items) = drive.recycle_list().await {
            let ids: Vec<String> = items
                .iter()
                .filter(|r| r.name.starts_with(PREFIX))
                .map(|r| r.id.clone())
                .collect();
            if ids.is_empty() {
                break;
            }
            let _ = drive.recycle_delete(&ids).await;
        }
    }
}

fn hex4() -> String {
    wp_core::util::random_hex(4)
}

#[tokio::test]
#[ignore = "需要真实 PikPak 账号（设置 PIKPAK_LOGIN 或 PIKPAK_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 PIKPAK_LOGIN / PIKPAK_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-pikpak-real-{}-{}",
        std::process::id(),
        hex4()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let work_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-pikpak-files-{}-{}",
        std::process::id(),
        hex4()
    ));
    std::fs::create_dir_all(&work_dir).unwrap();

    let drive: Arc<dyn Drive> = wp_drive_pikpak::create(DriveInit {
        id: "pikpak".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建 PikPak 适配器失败");

    let mut failures: Vec<String> = Vec::new();
    let mut pass = 0usize;

    // 先清历史遗留
    cleanup(drive.as_ref()).await;

    // ── 1. 登录 / 账号 ──
    let info = match drive.login_cookie(&login).await {
        Ok(i) => {
            pass += 1;
            println!("  ✓ login_cookie（真实账号）");
            i
        }
        Err(e) => {
            println!("  ✗ login_cookie：{e}");
            let _ = std::fs::remove_dir_all(&data_dir);
            let _ = std::fs::remove_dir_all(&work_dir);
            panic!("PikPak 登录失败：{e}");
        }
    };
    println!(
        "    account: display={} user_name={} user_id={} vip={:?} quota={}",
        info.display_name,
        info.user_name,
        info.user_id,
        info.vip,
        info.quota.map(|q| q.summary()).unwrap_or_default()
    );
    if info.user_id.trim().is_empty() {
        failures.push("account：user_id 为空".into());
    } else {
        pass += 1;
        println!("  ✓ account.user_id");
    }
    if info.quota.map(|q| q.total > 0).unwrap_or(false) {
        pass += 1;
        println!("  ✓ account.quota（真实接口 /drive/v1/about）");
    } else {
        failures.push("account：quota 为空".into());
    }

    // 直接 account() 再查一次（验证会话持久化）
    match drive.account().await {
        Ok(i2) => {
            if i2.user_id == info.user_id {
                pass += 1;
                println!("  ✓ account() 二次调用");
            } else {
                failures.push("account() 二次调用 user_id 不一致".into());
            }
        }
        Err(e) => failures.push(format!("account() 二次调用：{e}")),
    }

    // ── 2. 根目录浏览 ──
    let root = match drive.list("/").await {
        Ok(v) => {
            pass += 1;
            println!("  ✓ list(\"/\")：{} 项", v.len());
            v
        }
        Err(e) => {
            failures.push(format!("list(\"/\")：{e}"));
            cleanup(drive.as_ref()).await;
            let _ = std::fs::remove_dir_all(&data_dir);
            let _ = std::fs::remove_dir_all(&work_dir);
            panic!("根目录列表失败，无法继续：{failures:?}");
        }
    };
    let root_entry = match drive.stat("/").await {
        Ok(e) => {
            pass += 1;
            println!("  ✓ stat(\"/\")");
            e
        }
        Err(e) => {
            failures.push(format!("stat(\"/\")：{e}"));
            wp_core::model::RemoteEntry {
                id: "/".into(),
                path: "/".into(),
                is_dir: true,
                ..Default::default()
            }
        }
    };
    // 缩略图：若根目录有带 thumbnail_link 的条目则拉取校验（没有则跳过，不算失败）
    if let Some(te) = root.iter().find(|e| e.thumbnail.is_some()) {
        match drive.fetch_thumbnail(te).await {
            Ok(b) if !b.is_empty() => {
                pass += 1;
                println!("  ✓ fetch_thumbnail（{}：{} 字节）", te.name, b.len());
            }
            Ok(_) => failures.push("fetch_thumbnail 返回空字节".into()),
            Err(e) => failures.push(format!("fetch_thumbnail：{e}")),
        }
    } else {
        println!("  - fetch_thumbnail：根目录无带缩略图条目，跳过（不判失败）");
    }
    let _ = (&root_entry, &root);

    // ── 3. 建目录 / 嵌套目录 ──
    let tag = hex4();
    let dir_path = format!("/{PREFIX}dir_{tag}");
    let dir = match drive.ensure_dir(&dir_path).await {
        Ok(e) => {
            pass += 1;
            println!("  ✓ ensure_dir {dir_path}（id={}）", e.id);
            e
        }
        Err(e) => {
            failures.push(format!("ensure_dir：{e}"));
            cleanup(drive.as_ref()).await;
            let _ = std::fs::remove_dir_all(&data_dir);
            let _ = std::fs::remove_dir_all(&work_dir);
            panic!("建目录失败，无法继续：{failures:?}");
        }
    };
    if dir.is_dir && !dir.id.is_empty() {
        pass += 1;
    } else {
        failures.push("ensure_dir 返回条目缺少 id 或不是目录".into());
    }
    let sub_path = format!("{dir_path}/sub_{tag}");
    if let Ok(e) = drive.ensure_dir(&sub_path).await {
        if e.is_dir && e.id != dir.id && e.path == sub_path {
            pass += 1;
            println!("  ✓ ensure_dir 嵌套子目录 {sub_path}");
        } else {
            failures.push("嵌套目录返回异常".into());
        }
    } else {
        failures.push("嵌套 ensure_dir 失败".into());
    }
    // 幂等
    if let Ok(e) = drive.ensure_dir(&dir_path).await {
        if e.id == dir.id {
            pass += 1;
            println!("  ✓ ensure_dir 幂等");
        } else {
            failures.push("ensure_dir 幂等失败（返回了不同 id）".into());
        }
    } else {
        failures.push("ensure_dir 幂等再次调用失败".into());
    }

    // ── 4. 上传（小文件）→ 下载逐字节校验 ──
    let content: Vec<u8> = (0..4321u32)
        .map(|i| ((i * 37 + 11) % 251) as u8)
        .collect();
    let local_file = work_dir.join(format!("{PREFIX}upload_{tag}.bin"));
    std::fs::write(&local_file, &content).unwrap();
    let uploaded = match drive
        .upload(&local_file, &dir_path, &UploadOptions::default(), progress())
        .await
    {
        Ok(e) => {
            pass += 1;
            println!("  ✓ upload 小文件（{} 字节 → id={}）", e.size, e.id);
            e
        }
        Err(e) => {
            failures.push(format!("upload 小文件：{e}"));
            cleanup(drive.as_ref()).await;
            let _ = std::fs::remove_dir_all(&data_dir);
            let _ = std::fs::remove_dir_all(&work_dir);
            panic!("上传失败，无法继续：{failures:?}");
        }
    };
    if uploaded.size == content.len() as u64 && !uploaded.id.is_empty() {
        pass += 1;
    } else {
        failures.push(format!(
            "upload 返回条目异常：size={} id={}",
            uploaded.size, uploaded.id
        ));
    }
    // 列表确认
    match drive.list(&dir_path).await {
        Ok(items) => {
            if items.iter().any(|e| e.name == uploaded.name && e.size == content.len() as u64) {
                pass += 1;
                println!("  ✓ list 确认刚上传文件");
            } else {
                failures.push(format!(
                    "上传后列表未找到 {}（列表：{:?}）",
                    uploaded.name,
                    items.iter().map(|e| e.name.clone()).collect::<Vec<_>>()
                ));
            }
        }
        Err(e) => failures.push(format!("上传后 list：{e}")),
    }
    // download 逐字节校验
    let dl_file = work_dir.join(format!("{PREFIX}downloaded_{tag}.bin"));
    let dl_opts = DownloadOptions {
        save_as: Some(dl_file.clone()),
        segments: 1,
        segment_threshold: u64::MAX,
        resume: false,
        limit_bps: 0,
    };
    match drive
        .download(&uploaded.path, &dl_file, &dl_opts, progress())
        .await
    {
        Ok(n) => {
            let got = std::fs::read(&dl_file).unwrap_or_default();
            if n == content.len() as u64 && got == content {
                pass += 1;
                println!("  ✓ download 逐字节一致（{} 字节）", got.len());
            } else {
                failures.push(format!(
                    "download 校验失败：n={n} got={} expected={}",
                    got.len(),
                    content.len()
                ));
            }
        }
        Err(e) => failures.push(format!("download：{e}")),
    }
    // direct_link + Range 取前 16 字节
    match drive.direct_link(&uploaded.path).await {
        Ok(link) => {
            if link.url.starts_with("https://") && link.size == content.len() as u64 {
                pass += 1;
                println!("  ✓ direct_link（expire_at={:?}）", link.expire_at);
            } else {
                failures.push(format!(
                    "direct_link 返回异常：url={} size={}",
                    link.url.chars().take(40).collect::<String>(),
                    link.size
                ));
            }
            let cli = reqwest::Client::builder().build().unwrap();
            match cli
                .get(&link.url)
                .header("Range", "bytes=0-15")
                .send()
                .await
            {
                Ok(r) if r.status().as_u16() == 206 => {
                    let b = r.bytes().await.unwrap_or_default();
                    if b.as_ref() == &content[..16] {
                        pass += 1;
                        println!("  ✓ direct_link Range 206 前 16 字节一致");
                    } else {
                        failures.push("direct_link 前 16 字节不一致".into());
                    }
                }
                Ok(r) => failures.push(format!("direct_link Range 状态异常：{}", r.status())),
                Err(e) => failures.push(format!("direct_link GET：{e}")),
            }
        }
        Err(e) => failures.push(format!("direct_link：{e}")),
    }

    // ── 5. 上传 0 字节 ──
    let zero_file = work_dir.join(format!("{PREFIX}zero_{tag}.bin"));
    std::fs::write(&zero_file, b"").unwrap();
    match drive
        .upload(&zero_file, &dir_path, &UploadOptions::default(), progress())
        .await
    {
        Ok(e) => {
            if e.size == 0 && !e.id.is_empty() {
                pass += 1;
                println!("  ✓ upload 0 字节（id={}）", e.id);
            } else {
                failures.push(format!("0 字节上传返回异常：size={} id={}", e.size, e.id));
            }
        }
        Err(e) => failures.push(format!("0 字节上传：{e}")),
    }

    // ── 6. 搜索 ──
    let kw = format!("{PREFIX}upload_{tag}");
    match drive.search(&kw, "/").await {
        Ok(items) => {
            if items.iter().any(|e| e.name == uploaded.name) {
                pass += 1;
                println!("  ✓ search 全盘命中（{} 项）", items.len());
            } else {
                failures.push(format!(
                    "search 未命中 {kw}（返回：{:?}）",
                    items.iter().map(|e| e.name.clone()).collect::<Vec<_>>()
                ));
            }
        }
        Err(e) => failures.push(format!("search：{e}")),
    }
    match drive.search(&kw, &dir_path).await {
        Ok(items) => {
            if items.iter().any(|e| e.name == uploaded.name) {
                pass += 1;
                println!("  ✓ search 目录范围命中");
            } else {
                failures.push("search 目录范围未命中".into());
            }
        }
        Err(e) => failures.push(format!("search 目录范围：{e}")),
    }

    // ── 7. 分类 ──
    for cat in ["video", "audio", "image", "doc", "app", "other", "all"] {
        match drive.category_list(cat).await {
            Ok(items) => {
                if cat == "doc" || cat == "other" || cat == "all" {
                    // 上传的 .bin 是 application/octet-stream → other / all
                    let hit = items.iter().any(|e| e.name == uploaded.name);
                    if cat == "doc" {
                        pass += 1; // 仅验证接口可用
                        println!("  ✓ category_list(doc) 可用（{} 项）", items.len());
                    } else if hit {
                        pass += 1;
                        println!("  ✓ category_list({cat}) 命中上传文件（{} 项）", items.len());
                    } else {
                        failures.push(format!(
                            "category_list({cat}) 未包含上传的 {}（{} 项）",
                            uploaded.name,
                            items.len()
                        ));
                    }
                } else {
                    pass += 1;
                    println!("  ✓ category_list({cat}) 可用（{} 项）", items.len());
                }
            }
            Err(e) => failures.push(format!("category_list({cat})：{e}")),
        }
    }

    // ── 8. 重命名 ──
    let new_name = format!("{PREFIX}renamed_{tag}.bin");
    let new_path = format!("{dir_path}/{new_name}");
    match drive.rename(&uploaded.path, &new_name).await {
        Ok(e) => {
            if e.name == new_name && e.path == new_path {
                pass += 1;
                println!("  ✓ rename → {new_name}");
            } else {
                failures.push(format!("rename 返回异常：name={} path={}", e.name, e.path));
            }
        }
        Err(e) => failures.push(format!("rename：{e}")),
    }

    // ── 9. 复制到根目录 → 移动回测试目录 ──
    let copied_path = format!("/{new_name}");
    match drive.copy_entries(&[new_path.clone()], "/").await {
        Ok(rep) if rep.failed == 0 => {
            pass += 1;
            println!("  ✓ copy_entries → /");
        }
        Ok(rep) => failures.push(format!("copy_entries 部分失败：{:?}", rep.errors)),
        Err(e) => failures.push(format!("copy_entries：{e}")),
    }
    // 等异步复制落定
    let mut copied_ok = false;
    for _ in 0..6 {
        if drive.stat(&copied_path).await.is_ok() {
            copied_ok = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if copied_ok {
        pass += 1;
        println!("  ✓ 复制结果出现在根目录");
    } else {
        failures.push("复制结果未出现在根目录".into());
    }
    match drive.move_entries(&[copied_path.clone()], &dir_path).await {
        Ok(rep) if rep.failed == 0 => {
            pass += 1;
            println!("  ✓ move_entries 复制件 → {dir_path}");
        }
        Ok(rep) => failures.push(format!("move_entries 部分失败：{:?}", rep.errors)),
        Err(e) => failures.push(format!("move_entries：{e}")),
    }

    // ── 10. 分享：创建 / 列表 / 解析 / 同账号转存被拒 / 取消 ──
    let share_title = format!("{PREFIX}share_{tag}");
    match drive
        .create_share(
            &[new_path.clone()],
            &ShareOptions {
                expire_days: 7,
                password: None,
                title: share_title.clone(),
            },
        )
        .await
    {
        Ok(s) => {
            if s.share_id.is_empty() || !s.url.contains("/s/") {
                failures.push(format!("create_share 返回异常：id={} url={}", s.share_id, s.url));
            } else {
                pass += 1;
                println!("  ✓ create_share（id={} expire_at={:?}）", s.share_id, s.expire_at);
            }
            // 列表里能找到
            match drive.list_shares().await {
                Ok(list) => {
                    if list.iter().any(|x| x.share_id == s.share_id) {
                        pass += 1;
                        println!("  ✓ list_shares 包含新分享");
                    } else {
                        failures.push("list_shares 未包含新分享".into());
                    }
                }
                Err(e) => failures.push(format!("list_shares：{e}")),
            }
            // 解析分享链接（自己的分享可见）
            match drive.share_info(&s.url, "").await {
                Ok(d) => {
                    if d.files.iter().any(|f| f.name == new_name) {
                        pass += 1;
                        println!("  ✓ share_info 解析到 {} 个文件", d.files.len());
                    } else {
                        failures.push(format!(
                            "share_info 未解析到 {new_name}（files={:?}）",
                            d.files.iter().map(|f| f.name.clone()).collect::<Vec<_>>()
                        ));
                    }
                }
                Err(e) => failures.push(format!("share_info：{e}")),
            }
            // 同账号转存 → 预期被服务端拒绝（file_restore_own）
            match drive.save_shared(&s.url, "", &dir_path).await {
                Ok(_) => {
                    // 服务端若未来放开同账号转存，也算通过（记录说明）
                    pass += 1;
                    println!("  🟡 save_shared 同账号转存竟然成功（服务端策略变化，值得复核）");
                }
                Err(e) => {
                    let t = e.to_string();
                    if t.contains("file_restore_own") || t.contains("不允许转存自己") {
                        pass += 1;
                        println!("  ✓ save_shared 同账号被拒（file_restore_own，符合预期）");
                    } else {
                        failures.push(format!("save_shared 非预期错误：{e}"));
                    }
                }
            }
            // 取消
            match drive.cancel_shares(&[s.share_id.clone()]).await {
                Ok(rep) if rep.failed == 0 => {
                    pass += 1;
                    println!("  ✓ cancel_shares");
                }
                Ok(rep) => failures.push(format!("cancel_shares 失败：{:?}", rep.errors)),
                Err(e) => failures.push(format!("cancel_shares：{e}")),
            }
        }
        Err(e) => failures.push(format!("create_share：{e}")),
    }

    // ── 11. 回收站：删除 → 列表 → 恢复 → 再删 → 彻底删除 ──
    match drive.delete(&[new_path.clone()]).await {
        Ok(rep) if rep.failed == 0 => {
            pass += 1;
            println!("  ✓ delete（进回收站）");
        }
        Ok(rep) => failures.push(format!("delete 失败：{:?}", rep.errors)),
        Err(e) => failures.push(format!("delete：{e}")),
    }
    let mut trash_id = String::new();
    for _ in 0..8 {
        if let Ok(items) = drive.recycle_list().await {
            if let Some(it) = items.iter().find(|r| r.name == new_name) {
                trash_id = it.id.clone();
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    if trash_id.is_empty() {
        failures.push("recycle_list 未找到刚删除的条目".into());
    } else {
        pass += 1;
        println!("  ✓ recycle_list 找到 {new_name}（id={trash_id}）");
        // 恢复
        match drive.recycle_restore(&[trash_id.clone()]).await {
            Ok(rep) if rep.failed == 0 => {
                let mut back = false;
                for _ in 0..8 {
                    if drive.stat(&new_path).await.is_ok() {
                        back = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                }
                if back {
                    pass += 1;
                    println!("  ✓ recycle_restore 恢复成功");
                } else {
                    failures.push("恢复后原路径仍不存在".into());
                }
            }
            Ok(rep) => failures.push(format!("recycle_restore 失败：{:?}", rep.errors)),
            Err(e) => failures.push(format!("recycle_restore：{e}")),
        }
        // 再删 → 彻底删除
        let _ = drive.delete(&[new_path.clone()]).await;
        let mut trash_id2 = String::new();
        for _ in 0..8 {
            if let Ok(items) = drive.recycle_list().await {
                if let Some(it) = items.iter().find(|r| r.name == new_name) {
                    trash_id2 = it.id.clone();
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        }
        if trash_id2.is_empty() {
            failures.push("二次删除后回收站未找到条目".into());
        } else {
            match drive.recycle_delete(&[trash_id2.clone()]).await {
                Ok(rep) if rep.failed == 0 => {
                    let mut gone = false;
                    for _ in 0..8 {
                        if let Ok(items) = drive.recycle_list().await {
                            if !items.iter().any(|r| r.id == trash_id2) {
                                gone = true;
                                break;
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                    }
                    if gone {
                        pass += 1;
                        println!("  ✓ recycle_delete 彻底删除（回收站已消失）");
                    } else {
                        failures.push("彻底删除后回收站仍列出该条目".into());
                    }
                }
                Ok(rep) => failures.push(format!("recycle_delete 失败：{:?}", rep.errors)),
                Err(e) => failures.push(format!("recycle_delete：{e}")),
            }
        }
    }

    // ── 12. 写权限探测（自建自删，不留残留） ──
    match drive.write_probe().await {
        Ok(msg) => {
            pass += 1;
            println!("  ✓ write_probe：{msg}");
        }
        Err(e) => failures.push(format!("write_probe：{e}")),
    }

    // ── 清理 ──
    cleanup(drive.as_ref()).await;
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&work_dir);
    println!("\nPikPak E2E：通过 {pass} 项，失败 {} 项", failures.len());
    if !failures.is_empty() {
        panic!("PikPak E2E 失败项：{failures:#?}");
    }
}
