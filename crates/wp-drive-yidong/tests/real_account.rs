//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实移动云盘账号）。
//!
//! 运行方式：
//!
//! ```bash
//! YD_LOGIN_FILE=/tmp/yidong_login.json cargo test -p wp-drive-yidong --test real_account -- --ignored --nocapture
//! ```
//!
//! `YD_LOGIN_FILE` 指向浏览器登录回传 JSON（或 Cookie 文本）；也可以直接设 `YD_LOGIN`
//! 为整段 JSON / Cookie / `authorization` 值。测试只创建 `yd_e2e_*` 前缀的临时目录/文件，
//! 结束时清理到回收站并彻底删除；不会清空回收站里其它条目，也不会动已有真实文件。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "yd_e2e_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("YD_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("YD_LOGIN_FILE") {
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

/// 清理历史遗留的本测试前缀条目（根目录 + 回收站），不碰其它文件。
async fn cleanup(drive: &dyn Drive) {
    // 取消上次失败遗留的测试分享（标题/链接含 yd_e2e_ 或标题就是测试目录名）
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
#[ignore = "需要真实移动云盘账号（设置 YD_LOGIN 或 YD_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 YD_LOGIN / YD_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-yidong-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_yidong::create(DriveInit {
        id: "yidong".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建适配器");

    // 1. 登录 + 账号信息
    let acc = drive.login_cookie(&login).await.expect("登录");
    // 0. 登录后清掉上次失败遗留的测试前缀条目/分享（只动 yd_e2e_*）
    cleanup(drive.as_ref()).await;
    eprintln!(
        "账号：{}（{}），容量={:?}",
        acc.display_name, acc.user_name, acc.quota
    );
    assert!(!acc.display_name.trim().is_empty());
    assert!(acc.user_name.chars().filter(|c| c.is_ascii_digit()).count() >= 7);
    let acc2 = drive.account().await.expect("account");
    assert_eq!(acc.display_name, acc2.display_name);
    assert_eq!(acc.user_id, acc2.user_id);
    let quota = acc.quota.expect("应返回容量");
    assert!(quota.total > 0, "容量 total 应 > 0");
    assert!(quota.used <= quota.total, "已用不应超过总量");

    // 2. 临时目录 + 本地测试文件
    let hex = wp_core::util::random_hex(6);
    let dir_name = format!("{PREFIX}{hex}");
    let dir = format!("/{dir_name}");
    let sub = format!("{dir}/sub");
    drive.ensure_dir(&dir).await.expect("建目录");
    drive.ensure_dir(&sub).await.expect("建子目录");
    let local_dir = data_dir.join("本地");
    std::fs::create_dir_all(&local_dir).unwrap();
    let small_local = local_dir.join("yd_e2e_small.txt");
    let small_body = b"yidong real account smoke test 2026-12-31\nhello yun.139.com\n";
    std::fs::write(&small_local, small_body).unwrap();
    // 25MB（>20MB 但 <=200MB）：验证单分片大文件走 200MB 阈值分支
    let big_local = local_dir.join("yd_e2e_big.bin");
    let big_size: usize = 25 * 1024 * 1024;
    let mut big = vec![0u8; big_size];
    for (i, b) in big.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    std::fs::write(&big_local, &big).unwrap();
    let ov_local1 = local_dir.join("yd_e2e_ov.txt");
    let ov1_body = b"overwrite-probe-v1\n";
    let ov2_body = b"overwrite-probe-v2-longer-content\n";
    std::fs::write(&ov_local1, ov1_body).unwrap();
    let sub_local = local_dir.join("yd_e2e_sub.txt");
    std::fs::write(&sub_local, b"subdir file\n").unwrap();

    // 3. 上传小文件 + 25MB 单分片 + 列目录 + stat
    let e_small = drive
        .upload(&small_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传小文件");
    assert_eq!(e_small.name, "yd_e2e_small.txt");
    assert_eq!(e_small.size, small_body.len() as u64);
    assert!(!e_small.id.is_empty());
    eprintln!("上传小文件 → id={} name={}", e_small.id, e_small.name);

    let e_big = drive
        .upload(&big_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 25MB 文件（单分片）");
    assert_eq!(e_big.name, "yd_e2e_big.bin");
    assert_eq!(e_big.size, big_size as u64);

    let entries = drive.list(&dir).await.expect("列目录");
    assert!(entries.iter().any(|e| e.name == "yd_e2e_small.txt"));
    assert!(entries.iter().any(|e| e.name == "yd_e2e_big.bin"));
    let st = drive
        .stat(&format!("{dir}/yd_e2e_small.txt"))
        .await
        .expect("stat");
    assert_eq!(st.size, small_body.len() as u64);
    assert!(!st.is_dir);

    // 4. 直链 + 下载校验（小文件 + 25MB）
    let link = drive
        .direct_link(&format!("{dir}/yd_e2e_small.txt"))
        .await
        .expect("直链");
    assert!(link.url.starts_with("http"));
    assert!(link.url.contains("X-Amz-Signature") || link.url.contains("Signature"));
    assert_eq!(link.size, small_body.len() as u64);
    let dl_small = local_dir.join("dl_small.txt");
    let n = drive
        .download(
            &format!("{dir}/yd_e2e_small.txt"),
            &dl_small,
            &DownloadOptions {
                save_as: Some(dl_small.clone()),
                ..Default::default()
            },
            progress(),
        )
        .await
        .expect("下载小文件");
    assert_eq!(n, small_body.len() as u64);
    assert_eq!(std::fs::read(&dl_small).unwrap(), small_body);
    let dl_big = local_dir.join("dl_big.bin");
    let n = drive
        .download(
            &format!("{dir}/yd_e2e_big.bin"),
            &dl_big,
            &DownloadOptions {
                save_as: Some(dl_big.clone()),
                ..Default::default()
            },
            progress(),
        )
        .await
        .expect("下载 25MB 文件");
    assert_eq!(n, big_size as u64);
    assert_eq!(std::fs::read(&dl_big).unwrap(), big, "25MB 上传下载应字节一致");

    // 5. 重名覆盖语义：
    //    - 不同内容同名 → 先删旧再上传，名字保持原名、目录里只有一个；
    //    - 相同内容同名 → 复用已有条目（不重复上传）。
    let ov1 = drive
        .upload(&ov_local1, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 ov v1");
    assert_eq!(ov1.name, "yd_e2e_ov.txt");
    assert_eq!(ov1.size, ov1_body.len() as u64);
    // 本地同名文件换成不同内容，再上传 → 应覆盖远端同名文件且保持原名
    std::fs::write(&ov_local1, ov2_body).unwrap();
    let ov2 = drive
        .upload(&ov_local1, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 ov v2（同名覆盖）");
    assert_eq!(ov2.name, "yd_e2e_ov.txt", "覆盖上传应保持原名");
    assert_eq!(ov2.size, ov2_body.len() as u64);
    assert_ne!(ov2.id, ov1.id, "覆盖后应是新 fileId（旧文件进回收站）");
    let entries = drive.list(&dir).await.expect("列目录2");
    let ovs: Vec<_> = entries.iter().filter(|e| e.name == "yd_e2e_ov.txt").collect();
    assert_eq!(ovs.len(), 1, "覆盖后同名文件应只有一个：{ovs:?}");
    assert_eq!(ovs[0].id, ov2.id);
    // 相同内容再次上传：命中去重，返回同一 id
    let ov2_again = drive
        .upload(&ov_local1, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 ov v2 再次（内容相同）");
    assert_eq!(ov2_again.id, ov2.id, "相同内容重复上传应复用已有 fileId");
    assert_eq!(ov2_again.name, "yd_e2e_ov.txt");

    // 6. 重命名 → 复制到根 → 移动回子目录
    let renamed = drive
        .rename(&format!("{dir}/yd_e2e_small.txt"), "yd_e2e_renamed.txt")
        .await
        .expect("重命名");
    assert_eq!(renamed.name, "yd_e2e_renamed.txt");
    let _ = drive
        .stat(&format!("{dir}/yd_e2e_renamed.txt"))
        .await
        .expect("改名后应存在");
    let report = drive
        .copy_entries(&[format!("{dir}/yd_e2e_renamed.txt")], "/")
        .await
        .expect("复制到根");
    assert!(report.is_ok(), "{report:?}");
    let _ = drive
        .stat("/yd_e2e_renamed.txt")
        .await
        .expect("复制后应存在于根目录");
    let report = drive
        .move_entries(&["/yd_e2e_renamed.txt".to_string()], &sub)
        .await
        .expect("移动到子目录");
    assert!(report.is_ok(), "{report:?}");
    let _ = drive
        .stat(&format!("{sub}/yd_e2e_renamed.txt"))
        .await
        .expect("移动后应存在于子目录");
    // 子目录里再传一个文件
    let sub_e = drive
        .upload(&sub_local, &sub, &UploadOptions::default(), progress())
        .await
        .expect("上传子目录文件");
    assert_eq!(sub_e.path, format!("{sub}/yd_e2e_sub.txt"));

    // 7. 搜索：已知真实文件应立即可搜到；测试文件受索引延迟影响，轮询等待（最多 90s）
    let mut known = Vec::new();
    for _ in 0..20 {
        known = drive.search("产品手册", "/").await.expect("搜索已知文件");
        if !known.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    assert!(!known.is_empty(), "搜索已知文件「产品手册」应有结果");
    assert!(
        known.iter().any(|e| e.name.contains("产品手册")),
        "搜索结果应包含产品手册：{known:?}"
    );
    assert!(
        known.iter().all(|e| !e.path.is_empty()),
        "根目录搜索结果应能拼出路径：{known:?}"
    );
    let mut found = Vec::new();
    for _ in 0..30 {
        found = drive.search(PREFIX, "/").await.expect("搜索测试文件");
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    if found.is_empty() {
        eprintln!("提示：测试文件索引尚未建立（服务端异步索引），跳过搜索命中/目录过滤断言");
    } else {
        eprintln!("搜索命中 {} 项：{:?}", found.len(), found.iter().map(|e| &e.path).collect::<Vec<_>>());
        // 限定目录搜索：只保留该目录的直接子项（存在索引延迟，结果可能为空，不强制非空）
        if let Ok(scoped) = drive.search(PREFIX, &dir).await {
            assert!(
                scoped.iter().all(|e| e.path.starts_with(&format!("{dir}/"))),
                "限定目录搜索的结果都应位于 {dir} 下：{scoped:?}"
            );
        }
    }

    // 8. 分类浏览：文档（真实 PDF 应在其中）；全部=根目录；其它分类允许为空
    let docs = drive.category_list("doc").await.expect("分类 doc");
    assert!(
        docs.iter().any(|e| e.name.contains("产品手册") || e.name.ends_with(".pdf")),
        "文档分类应包含 PDF：{docs:?}"
    );
    let all = drive.category_list("all").await.expect("分类 all");
    assert!(all.iter().any(|e| e.name == dir_name), "all 应等于根目录列表");
    let _ = drive.category_list("image").await.expect("分类 image");
    let _ = drive.category_list("video").await.expect("分类 video");
    let err = drive.category_list("bogus").await;
    assert!(err.is_err(), "未知分类应报错");

    // 9. 缩略图：根目录里有缩略图的条目（PDF 实测带 Small/Large）应能取到图片字节
    let root = drive.list("/").await.expect("根目录");
    if let Some(with_thumb) = root.iter().find(|e| e.thumbnail.is_some()) {
        let bytes = drive
            .fetch_thumbnail(with_thumb)
            .await
            .expect("取缩略图");
        assert!(!bytes.is_empty());
        assert!(
            bytes.starts_with(&[0x89, b'P', b'N', b'G']) || bytes.starts_with(&[0xFF, 0xD8]),
            "缩略图应为 PNG/JPEG：{:?}",
            &bytes[..bytes.len().min(8)]
        );
        eprintln!("缩略图 OK：{}（{} 字节）", with_thumb.name, bytes.len());
    } else {
        eprintln!("提示：根目录没有带缩略图的条目，跳过缩略图断言");
    }

    // 10. 分享：创建（1 天）→ 列表 → 解析 → 同账号转存受限 → 取消 → 列表
    let share = drive
        .create_share(
            &[dir.clone()],
            &ShareOptions {
                expire_days: 1,
                password: None,
                title: String::new(),
            },
        )
        .await
        .expect("创建分享");
    assert!(!share.share_id.is_empty(), "分享应返回 linkID");
    assert!(
        share.url.contains("/shareweb/#/w/i/"),
        "分享链接：{}",
        share.url
    );
    assert!(!share.password.is_empty(), "分享应带提取码");
    assert_eq!(share.title, dir_name);
    eprintln!("分享：{}（提取码 {}）", share.url, share.password);
    let shares = drive.list_shares().await.expect("分享列表");
    assert!(
        shares.iter().any(|s| s.share_id == share.share_id),
        "分享列表应包含新建分享：{shares:?}"
    );
    let detail = drive
        .share_info(&share.url, &share.password)
        .await
        .expect("解析分享");
    assert_eq!(detail.title, dir_name);
    assert!(
        detail.files.iter().any(|e| e.is_dir && e.name == dir_name),
        "目录分享应列出目录条目：{:?}",
        detail.files
    );
    eprintln!("分享解析：{} 项，note={}", detail.files.len(), detail.note);
    // 同账号转存自己的分享：服务端 200000401，应给出明确错误
    let err = drive
        .save_shared(&share.url, &share.password, "/")
        .await
        .expect_err("转存自己的分享应失败");
    assert!(
        err.to_string().contains("200000401") || err.to_string().contains("拒绝转存"),
        "错误应说明同账号限制：{err}"
    );
    let report = drive
        .cancel_shares(&[share.share_id.clone()])
        .await
        .expect("取消分享");
    assert!(report.is_ok(), "{report:?}");
    let shares = drive.list_shares().await.expect("分享列表2");
    assert!(
        !shares.iter().any(|s| s.share_id == share.share_id),
        "取消后的分享不应再出现在列表"
    );

    // 11. 回收站：删除目录（含全部测试文件）→ 列表 → 恢复 → 再删 → 彻底删除
    let report = drive.delete(&[dir.clone()]).await.expect("删除临时目录");
    assert!(report.is_ok(), "{report:?}");
    let recycle = drive.recycle_list().await.expect("回收站列表");
    let item = recycle
        .iter()
        .find(|r| r.name == dir_name)
        .expect("回收站应出现被删目录");
    let dir_id = item.id.clone();
    assert!(item.is_dir);
    assert!(item.deleted_at.is_some());
    let report = drive
        .recycle_restore(&[dir_id.clone()])
        .await
        .expect("回收站恢复");
    assert!(report.is_ok(), "{report:?}");
    let _ = drive.stat(&dir).await.expect("恢复后目录应存在");
    let _ = drive
        .stat(&format!("{dir}/yd_e2e_renamed.txt"))
        .await
        .expect("恢复后目录内文件应存在");
    let report = drive.delete(&[dir.clone()]).await.expect("再次删除");
    assert!(report.is_ok(), "{report:?}");
    let recycle = drive.recycle_list().await.expect("回收站列表2");
    let item = recycle
        .iter()
        .find(|r| r.name == dir_name)
        .expect("回收站应再次出现被删目录");
    let dir_id = item.id.clone();
    let report = drive
        .recycle_delete(&[dir_id.clone()])
        .await
        .expect("彻底删除目录");
    assert!(report.is_ok(), "{report:?}");
    let recycle = drive.recycle_list().await.expect("回收站列表3");
    assert!(
        !recycle.iter().any(|r| r.id == dir_id),
        "彻底删除后回收站不应再有该目录"
    );

    // 12. write_probe（建临时目录再删）
    let probe = drive.write_probe().await.expect("write_probe");
    assert!(probe.contains("移动云盘"));

    // 13. 清理本测试前缀的回收站残留（如覆盖上传时旧文件）——只删自己的，不清空回收站
    let recycle = drive.recycle_list().await.unwrap_or_default();
    let ids: Vec<String> = recycle
        .iter()
        .filter(|r| r.name.starts_with(PREFIX))
        .map(|r| r.id.clone())
        .collect();
    if !ids.is_empty() {
        let _ = drive.recycle_delete(&ids).await;
    }
    let _ = drive.logout().await;
    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("真实账号冒烟测试全部通过 ✅");
}
