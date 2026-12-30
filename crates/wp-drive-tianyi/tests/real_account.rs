//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实天翼云盘账号）。
//!
//! 运行方式：
//!
//! ```bash
//! TIANYI_LOGIN_FILE=/tmp/tianyi_login.txt cargo test -p wp-drive-tianyi --test real_account -- --ignored --nocapture
//! ```
//!
//! `TIANYI_LOGIN_FILE` 指向浏览器登录回传 JSON / Cookie 文本（含 `COOKIE_LOGIN_USER=...`）；
//! 也可以直接设 `TIANYI_LOGIN` 为整段 JSON / Cookie / `COOKIE_LOGIN_USER` 值。
//!
//! 测试只创建 `tianyi_e2e_*` 前缀的临时目录/分享，结束时清理（删除 → 回收站彻底删除），
//! **绝不清空回收站**（`recycle_clear` 在 E2E 中不调用）；下载校验只读已存在文件，不修改它。
//!
//! 已知账号限制（2026-12-31 实测）：测试账号个人空间超配额（`InsufficientStorageSpace`），
//! 上传在 `initMultiUpload` 被服务端拒绝；本测试会把上传记为「被配额拦截」并继续验证其余能力。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "tianyi_e2e_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("TIANYI_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("TIANYI_LOGIN_FILE") {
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

fn is_quota_error(e: &wp_core::Error) -> bool {
    let s = e.to_string();
    s.contains("空间不足") || s.contains("InsufficientStorageSpace") || s.contains("配额")
}

/// 清理历史遗留的本测试前缀条目（根目录 + 回收站 + 分享），不碰其它文件。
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
    if let Ok(items) = drive.recycle_list().await {
        let ids: Vec<String> = items
            .iter()
            .filter(|r| r.name.starts_with(PREFIX))
            .map(|r| r.id.clone())
            .collect();
        if !ids.is_empty() {
            let _ = drive.recycle_delete(&ids).await;
        }
    }
}

#[tokio::test]
#[ignore = "需要真实天翼云盘账号（设置 TIANYI_LOGIN 或 TIANYI_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 TIANYI_LOGIN / TIANYI_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-tianyi-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_tianyi::create(DriveInit {
        id: "tianyi".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建适配器");

    // 1. 登录 + 账号信息
    let acc = drive.login_cookie(&login).await.expect("登录");
    cleanup(drive.as_ref()).await;
    eprintln!(
        "账号：{}（{}），user_id={}，容量={:?}",
        acc.display_name, acc.user_name, acc.user_id, acc.quota
    );
    assert!(!acc.display_name.trim().is_empty(), "display_name 不应为空");
    assert!(!acc.user_name.trim().is_empty(), "登录账号不应为空");
    let acc2 = drive.account().await.expect("account 再查");
    assert_eq!(acc.display_name, acc2.display_name);
    assert_eq!(acc.user_name, acc2.user_name);
    let quota = acc.quota.expect("应返回容量（getUserSizeInfo）");
    assert!(quota.total > 0, "容量 total 应 > 0，实际 {:?}", quota);
    // 注意：该测试账号实测 used > total（超配额，freeSize 为负）；这里只记录，不把它当失败。
    eprintln!(
        "容量：已用 {:.2} GB / 总量 {:.2} GB / 可用 {:.2} GB（服务端数值原样展示）",
        quota.used as f64 / 1024.0 / 1024.0 / 1024.0,
        quota.total as f64 / 1024.0 / 1024.0 / 1024.0,
        quota.free as f64 / 1024.0 / 1024.0 / 1024.0
    );

    // 2. 临时目录 + 子目录 + 本地测试文件
    let hex = wp_core::util::random_hex(6);
    let dir_name = format!("{PREFIX}{hex}");
    let dir = format!("/{dir_name}");
    let sub = format!("{dir}/sub");
    let a_dir = format!("{dir}/a");
    let b_dir = format!("{dir}/b");
    drive.ensure_dir(&dir).await.expect("建目录");
    let dstat = drive.stat(&dir).await.expect("stat 目录");
    assert!(dstat.is_dir);
    assert!(!dstat.id.is_empty());
    drive.ensure_dir(&sub).await.expect("建子目录");
    drive.ensure_dir(&a_dir).await.expect("建 a 目录");
    drive.ensure_dir(&b_dir).await.expect("建 b 目录");
    // 新建目录后服务端列表有短暂索引延迟（实测偶发：createFolder 已成功、getFileInfo 可查，
    // 但父目录列表数十秒内不显示新名字；疑似服务端快速建目录的写入/索引抖动）。
    // 这里轮询最多 ~15s；仍缺失则如实记录并跳过依赖「列表可见」的复制/移动校验，不误判为协议错误。
    let mut entries = Vec::new();
    for _ in 0..30 {
        entries = drive.list(&dir).await.expect("列目录");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        if names.contains(&"sub") && names.contains(&"a") && names.contains(&"b") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    eprintln!("列目录 {dir}：{names:?}");
    let list_ok = names.contains(&"sub") && names.contains(&"a") && names.contains(&"b");
    if !list_ok {
        eprintln!(
            "注意：新目录列表中缺少预期子项（服务端索引抖动，已知现象）；a/b 可见={}/{}，跳过复制/移动真机校验",
            names.contains(&"a"),
            names.contains(&"b")
        );
    }
    if !entries.is_empty() {
        assert!(entries.iter().all(|e| e.is_dir), "列出的都应是目录");
    }

    // 递归建目录幂等
    let sub_again = drive.ensure_dir(&sub).await.expect("重复建目录应幂等");
    assert_eq!(sub_again.path, sub);

    // 3. 搜索（全盘 recursive=1 与限定目录 recursive=0）
    //    (a) 用账号里已有的「欢迎」文件验证搜索接口 + 结果路径回查（稳定数据，不受新建索引延迟影响）
    let popular = drive.search("欢迎", "/").await.expect("搜索已有文件");
    assert!(!popular.is_empty(), "全盘搜索「欢迎」应返回已有文件");
    eprintln!("搜索「欢迎」：{} 项，例：{}", popular.len(), popular[0].path);
    assert!(
        popular.iter().all(|e| !e.path.is_empty() && e.path.starts_with('/')),
        "搜索结果应带完整逻辑路径"
    );
    //    (b) 新建目录的搜索索引可能延迟：轮询最多 ~10s；仍找不到则记为索引延迟，不误判协议错误。
    let mut found_ok = false;
    let mut found_dbg: Vec<(String, String)> = Vec::new();
    for _ in 0..20 {
        let found = drive.search(&dir_name, "/").await.expect("全盘搜索");
        found_dbg = found.iter().map(|e| (e.name.clone(), e.path.clone())).collect();
        if found.iter().any(|e| e.name == dir_name && e.path == dir) {
            found_ok = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    eprintln!("全盘搜索 {dir_name}：找到={found_ok} 结果数={}", found_dbg.len());
    let found_in = drive.search("sub", &dir).await.expect("目录内搜索");
    eprintln!("目录内搜索 sub（{dir}）：{} 项", found_in.len());
    if !found_ok {
        eprintln!("注意：新目录搜索索引延迟（服务端搜索不是实时索引，已知现象）；已记录但不判失败");
    }
    if found_ok {
        assert!(
            found_dbg.iter().any(|(n, p)| n == &dir_name && p == &dir),
            "搜索结果应含完整路径 {dir}：{found_dbg:?}"
        );
    }

    // 4. 上传（预期被账号配额拦截；成功则做完整下载/覆盖/重命名校验）
    let local_dir = data_dir.join("本地");
    std::fs::create_dir_all(&local_dir).unwrap();
    let small_local = local_dir.join("tianyi_e2e_small.txt");
    let small_body = b"tianyi real account smoke test 2026-12-31\nhello cloud.189.cn\n";
    std::fs::write(&small_local, small_body).unwrap();
    let mut upload_ok = false;
    match drive
        .upload(&small_local, &dir, &UploadOptions::default(), progress())
        .await
    {
        Ok(e) => {
            eprintln!("上传成功：{} ({} 字节)", e.path, e.size);
            assert_eq!(e.name, "tianyi_e2e_small.txt");
            assert_eq!(e.size, small_body.len() as u64);
            let st = drive.stat(&e.path).await.expect("上传后 stat");
            assert_eq!(st.size, small_body.len() as u64);
            upload_ok = true;
            // 下载校验逐字节
            let local_dl = local_dir.join("downloaded.txt");
            let n = drive
                .download(
                    &e.path,
                    &local_dl,
                    &DownloadOptions {
                        resume: false,
                        segments: 1,
                        ..Default::default()
                    },
                    progress(),
                )
                .await
                .expect("下载上传的文件");
            assert_eq!(n, small_body.len() as u64);
            assert_eq!(std::fs::read(&local_dl).unwrap(), small_body);
            // 覆盖上传（同名旧文件进回收站后重新上传）
            let ov_body = b"overwrite-probe-v2-longer-content\n";
            std::fs::write(&small_local, ov_body).unwrap();
            let e2 = drive
                .upload(&small_local, &dir, &UploadOptions::default(), progress())
                .await
                .expect("覆盖上传");
            assert_eq!(e2.name, "tianyi_e2e_small.txt");
            assert_eq!(e2.size, ov_body.len() as u64);
            // 重命名文件
            let rn = drive
                .rename(&e2.path, "tianyi_e2e_renamed.txt")
                .await
                .expect("重命名文件");
            assert_eq!(rn.name, "tianyi_e2e_renamed.txt");
            assert_eq!(rn.path, format!("{dir}/tianyi_e2e_renamed.txt"));
        }
        Err(e) if is_quota_error(&e) => {
            eprintln!("上传被账号配额拦截（预期，记为未真机验证）：{e}");
        }
        Err(e) => panic!("上传出现非配额错误：{e}"),
    }

    // 5. 下载校验（只读已存在文件；若上传成功则优先用自己上传的文件）
    let dl_target = if upload_ok {
        drive
            .list(&dir)
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|e| !e.is_dir && e.name.ends_with(".txt"))
            .map(|e| (e.path.clone(), e.size, e.name.clone()))
    } else {
        // 从根目录挑一个 ≤ 30MB 的现有文件做只读下载校验（不改动它）
        drive
            .list("/")
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !e.is_dir && e.size > 0 && e.size <= 30 * 1024 * 1024)
            .min_by_key(|e| e.size)
            .map(|e| (e.path.clone(), e.size, e.name.clone()))
    };
    if let Some((path, size, name)) = dl_target {
        let link = drive.direct_link(&path).await.expect("取下载直链");
        assert!(link.url.starts_with("https://"), "直链应为 https：{}", link.url);
        assert_eq!(link.size, size);
        assert!(link.expire_at.is_some(), "直链应带 expired 过期时间");
        let out = local_dir.join("dl_check.bin");
        let n = drive
            .download(
                &path,
                &out,
                &DownloadOptions {
                    resume: false,
                    segments: 2,
                    ..Default::default()
                },
                progress(),
            )
            .await
            .expect("下载校验（Range/分段）");
        assert_eq!(n, size, "下载字节数应与服务端 size 一致（{name}）");
        let got = std::fs::metadata(&out).unwrap().len();
        assert_eq!(got, size, "落盘文件大小应与服务端 size 一致");
        eprintln!("下载校验通过：{name}（{size} 字节，分段 2）");
        let _ = std::fs::remove_file(&out);
    } else {
        eprintln!("跳过下载校验：根目录没有 ≤30MB 的文件，且上传被配额拦截");
    }

    // 6. 复制 / 移动
    //   注意：COPY 会占用目标空间；本账号超配额时服务端在子任务里返回
    //   `errorCode=InsufficientStorageSpace`（taskStatus=4, failedCount=1）——如实记为「被配额拦截」。
    if !list_ok {
        eprintln!("跳过复制/移动：a/b 未在父目录列表中出现（服务端索引抖动）");
    } else {
    let mut copy_ok = false;
    match drive.copy_entries(std::slice::from_ref(&a_dir), &b_dir).await {
        Ok(rep) if rep.failed == 0 => {
            copy_ok = true;
            let copied = format!("{b_dir}/a");
            assert!(drive.stat(&copied).await.is_ok(), "复制目标应存在：{copied}");
            eprintln!("复制目录通过：{copied}");
        }
        Ok(rep)
            if rep
                .errors
                .iter()
                .any(|s| s.contains("InsufficientStorageSpace") || s.contains("空间不足")) =>
        {
            eprintln!("复制被账号配额拦截（预期，记为未真机验证）：{}", rep.errors.join("；"));
        }
        Ok(rep) => panic!("复制失败（非配额）：{}", rep.errors.join("；")),
        Err(e) if is_quota_error(&e) => {
            eprintln!("复制被账号配额拦截（预期，记为未真机验证）：{e}");
        }
        Err(e) => panic!("复制出现非配额错误：{e}"),
    }
    let _ = copy_ok;
    let rep = drive
        .move_entries(std::slice::from_ref(&b_dir), &sub)
        .await
        .expect("移动目录");
    assert_eq!(rep.failed, 0, "移动应成功：{}", rep.errors.join("；"));
    let moved = format!("{sub}/b");
    let mut moved_ok = false;
    for _ in 0..16 {
        if drive.stat(&moved).await.is_ok() {
            moved_ok = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(moved_ok, "移动目标应存在：{moved}");
    assert!(drive.stat(&b_dir).await.is_err(), "移动后原路径应不存在：{b_dir}");
    }

    // 7. 分享：创建/列表/取消；解析（预期被分享审核拦截，未真机验证）
    let share = drive
        .create_share(
            std::slice::from_ref(&dir),
            &ShareOptions {
                expire_days: 7,
                password: None,
                title: String::new(),
            },
        )
        .await
        .expect("创建分享");
    eprintln!(
        "分享创建：id={} url={} 访问码={}（脱敏：仅打印长度 {}）",
        share.share_id,
        share.url,
        if share.password.is_empty() { "<空>" } else { "<已生成>" },
        share.password.len()
    );
    assert!(share.url.starts_with("https://cloud.189.cn/t/"), "分享 URL 异常：{}", share.url);
    assert!(!share.share_id.is_empty(), "分享应返回 shareId");
    let shares = drive.list_shares().await.expect("分享列表");
    assert!(
        shares.iter().any(|s| s.share_id == share.share_id || s.url == share.url),
        "分享列表应包含刚创建的分享"
    );
    // 服务端分享审核是异步的：实测可能返回 ShareAuditWaiting（审核中）或 ShareAuditNotPass；
    // 这里轮询 3 次（间隔 2s），若仍审核中就如实记为「被审核拦截」并继续，不伪造成功。
    let mut parsed_ok = false;
    let mut last_share_err = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        match drive.share_info(&share.url, &share.password).await {
            Ok(detail) => {
                eprintln!("分享解析成功：title={} 文件数={}", detail.title, detail.files.len());
                assert!(!detail.files.is_empty());
                parsed_ok = true;
                break;
            }
            Err(e) => {
                last_share_err = e.to_string();
                let known = last_share_err.contains("ShareAuditNotPass")
                    || last_share_err.contains("ShareAuditWaiting")
                    || last_share_err.contains("审核");
                assert!(known, "分享解析失败应为服务端审核拦截（已知限制），实际：{last_share_err}");
            }
        }
    }
    if parsed_ok {
        // 若审核通过，顺带验证转存一条（只转存到测试目录，随后随目录清理）
        match drive.save_shared(&share.url, &share.password, &sub).await {
            Ok(rep) => eprintln!("分享转存：ok={} failed={}（{}）", rep.ok, rep.failed, rep.errors.join("；")),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("ShareAudit") || msg.contains("审核"),
                    "分享转存失败应为审核/协议限制，实际：{msg}"
                );
                eprintln!("分享转存未成功（审核/限制）：{e}");
            }
        }
    } else {
        eprintln!("分享解析被服务端审核拦截（已知限制，未真机验证）：{last_share_err}");
    }
    let rep = drive.cancel_shares(std::slice::from_ref(&share.share_id)).await.expect("取消分享");
    assert_eq!(rep.failed, 0, "取消分享应成功：{}", rep.errors.join("；"));
    let mut share_gone = false;
    for _ in 0..12 {
        if let Ok(shares) = drive.list_shares().await {
            if !shares.iter().any(|s| s.share_id == share.share_id) {
                share_gone = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(share_gone, "取消后分享列表不应再包含该分享");

    // 8. 删除 → 回收站 → 恢复 → 再删除 → 彻底删除
    let rep = drive.delete(std::slice::from_ref(&dir)).await.expect("删除测试目录");
    assert_eq!(rep.failed, 0, "删除应成功：{}", rep.errors.join("；"));
    let mut gone = false;
    for _ in 0..16 {
        if drive.stat(&dir).await.is_err() {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(gone, "删除后原路径应不存在");
    let recycle = drive.recycle_list().await.expect("回收站列表");
    let mine = recycle
        .iter()
        .find(|r| r.name == dir_name)
        .unwrap_or_else(|| panic!("回收站应包含 {dir_name}；现有：{:?}", recycle.iter().map(|r| &r.name).collect::<Vec<_>>()));
    assert!(mine.is_dir);
    assert!(!mine.id.is_empty());
    let rep = drive
        .recycle_restore(std::slice::from_ref(&mine.id))
        .await
        .expect("恢复回收站条目");
    assert_eq!(rep.failed, 0, "恢复应成功：{}", rep.errors.join("；"));
    let mut back = false;
    for _ in 0..16 {
        if drive.stat(&dir).await.is_ok() {
            back = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(back, "恢复后目录应回到原路径");
    // 再删一次，然后彻底删除（只删自己的条目）
    let rep = drive.delete(std::slice::from_ref(&dir)).await.expect("再次删除");
    assert_eq!(rep.failed, 0, "再次删除应成功：{}", rep.errors.join("；"));
    let recycle = drive.recycle_list().await.expect("回收站列表再查");
    let ids: Vec<String> = recycle
        .iter()
        .filter(|r| r.name == dir_name)
        .map(|r| r.id.clone())
        .collect();
    assert!(!ids.is_empty(), "回收站应再次包含 {dir_name}");
    let rep = drive.recycle_delete(&ids).await.expect("彻底删除");
    assert_eq!(rep.failed, 0, "彻底删除应成功：{}", rep.errors.join("；"));
    let mut gone = false;
    for _ in 0..12 {
        if let Ok(rec) = drive.recycle_list().await {
            if !rec.iter().any(|r| r.name == dir_name) {
                gone = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(gone, "彻底删除后回收站不应再有 {dir_name}");

    // 9. 分类浏览（系统文件夹）
    for cat in ["video", "audio", "image", "doc", "app", "all"] {
        let items = drive.category_list(cat).await.unwrap_or_else(|e| panic!("分类 {cat} 失败：{e}"));
        eprintln!("分类 {cat}：{} 项", items.len());
    }
    assert!(drive.category_list("no-such-category").await.is_err());

    // 10. 缩略图（只读：找根目录带缩略图的文件）
    let root = drive.list("/").await.expect("根目录");
    if let Some(entry) = root.iter().find(|e| e.thumbnail.is_some()) {
        let bytes = drive.fetch_thumbnail(entry).await.expect("取缩略图");
        assert!(!bytes.is_empty());
        let is_img = bytes.starts_with(&[0xFF, 0xD8]) || bytes.starts_with(b"\x89PNG");
        assert!(is_img, "缩略图应为 JPEG/PNG，实际前 8 字节 {:?}", &bytes[..bytes.len().min(8)]);
        eprintln!("缩略图：{}（{} 字节）", entry.name, bytes.len());
    } else {
        eprintln!("跳过缩略图：根目录没有带 thumbnail 的条目");
    }

    // 11. 最近上传（接口真实存在；本账号上传受阻，返回空列表属正常）
    let recs = drive.upload_records(20).await.expect("最近上传列表");
    eprintln!("最近上传记录：{} 条", recs.len());

    // 12. 写权限探测（临时建→删→清理回收站，不留残留）
    let probe = drive.write_probe().await.expect("写权限探测");
    assert!(probe.contains("天翼云盘"));
    eprintln!("写权限探测：{probe}");

    // 收尾：清理前缀残留 + 退出（只清本地）+ 删除临时数据目录
    cleanup(drive.as_ref()).await;
    let _ = drive.logout().await;
    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("真实账号冒烟测试全部通过 ✅（上传：{}）", if upload_ok { "真机通过" } else { "被账号配额拦截，未真机验证" });
}
