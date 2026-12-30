//! 真实账号端到端冒烟测试（默认 `#[ignore]`，因为需要联网 + 真实联通云盘账号）。
//!
//! 运行方式：
//!
//! ```bash
//! WO_TOKEN='11111111-...' cargo test -p wp-drive-unicom --test real_account -- --ignored --nocapture
//! ```
//!
//! 也可以把整段 `wocloudinfo` / Cookie 文本 / 浏览器登录回传 JSON 放进 `WO_TOKEN`
//! （适配器 `login_token` 统一解析）。测试会创建一个临时目录 `wo_real_<hex>`，
//! 覆盖：登录、账号容量、建目录、上传（含 9MB 多片）、列目录、直链、下载校验、
//! 重命名、复制、移动、分享创建/列表/解析/取消、删除/回收站恢复/彻底删除，最后清理。
//! 若环境变量未设置则直接跳过（不失败）。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit};

fn token_from_env() -> Option<String> {
    match std::env::var("WO_TOKEN") {
        Ok(t) if !t.trim().is_empty() => Some(t),
        _ => None,
    }
}

fn progress() -> wp_core::model::ProgressFn {
    Box::new(|_, _| true)
}

#[tokio::test]
#[ignore = "需要真实联通云盘账号（设置 WO_TOKEN）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(token) = token_from_env() else {
        eprintln!("跳过：未设置 WO_TOKEN");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-unicom-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_unicom::create(DriveInit {
        id: "unicom".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建适配器");

    // 1. 登录 + 账号信息
    let acc = drive.login_token(&token, "").await.expect("登录");
    eprintln!(
        "账号：{}（{}），VIP={}，容量={:?}",
        acc.display_name, acc.user_name, acc.vip, acc.quota
    );
    assert!(!acc.display_name.trim().is_empty());
    let acc2 = drive.account().await.expect("account");
    assert_eq!(acc.display_name, acc2.display_name);

    // 2. 临时目录 + 上传小文件 / 9MB 多片文件
    let dir_name = format!("wo_real_{}", wp_core::util::random_hex(6));
    let dir = format!("/{dir_name}");
    drive.ensure_dir(&dir).await.expect("建目录");
    let local_dir = data_dir.join("本地");
    std::fs::create_dir_all(&local_dir).unwrap();
    let small_local = local_dir.join("real_small.txt");
    let small_body = b"unicom real account smoke test 2026-12-30\n";
    std::fs::write(&small_local, small_body).unwrap();
    let big_local = local_dir.join("real_big.bin");
    let big_size: usize = 9 * 1024 * 1024;
    let mut big = vec![0u8; big_size];
    for (i, b) in big.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    std::fs::write(&big_local, &big).unwrap();

    let e1 = drive
        .upload(&small_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传小文件");
    assert_eq!(e1.name, "real_small.txt");
    assert_eq!(e1.size, small_body.len() as u64);
    let e2 = drive
        .upload(&big_local, &dir, &UploadOptions::default(), progress())
        .await
        .expect("上传 9MB 分片文件");
    assert_eq!(e2.name, "real_big.bin");
    assert_eq!(e2.size, big_size as u64);

    let entries = drive.list(&dir).await.expect("列目录");
    assert!(
        entries.iter().any(|e| e.name == "real_small.txt"),
        "列表里应出现上传的小文件：{entries:?}"
    );
    assert!(entries.iter().any(|e| e.name == "real_big.bin"));

    // 3. 直链 + 下载校验
    let link = drive
        .direct_link(&format!("{dir}/real_small.txt"))
        .await
        .expect("直链");
    assert!(link.url.starts_with("http"));
    assert_eq!(link.size, small_body.len() as u64);
    let dl_small = local_dir.join("dl_small.txt");
    let n = drive
        .download(
            &format!("{dir}/real_small.txt"),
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
            &format!("{dir}/real_big.bin"),
            &dl_big,
            &DownloadOptions {
                save_as: Some(dl_big.clone()),
                ..Default::default()
            },
            progress(),
        )
        .await
        .expect("下载 9MB 文件");
    assert_eq!(n, big_size as u64);
    assert_eq!(std::fs::read(&dl_big).unwrap(), big, "9MB 分片上传下载应字节一致");

    // 4. 重命名 → 复制到根目录 → 移动回临时目录
    let renamed = drive
        .rename(&format!("{dir}/real_small.txt"), "real_small_r.txt")
        .await
        .expect("重命名");
    assert_eq!(renamed.name, "real_small_r.txt");
    let report = drive
        .copy_entries(&[format!("{dir}/real_small_r.txt")], "/")
        .await
        .expect("复制");
    assert!(report.is_ok(), "{report:?}");
    let _ = drive.stat("/real_small_r.txt").await.expect("复制后应存在于根目录");
    let report = drive
        .move_entries(&["/real_small_r.txt".to_string()], &dir)
        .await
        .expect("移动");
    assert!(report.is_ok(), "{report:?}");
    let _ = drive
        .stat(&format!("{dir}/real_small_r.txt"))
        .await
        .expect("移动后应存在于临时目录");

    // 5. 分享：创建 → 列表 → 解析 → 取消
    let share = drive
        .create_share(
            &[format!("{dir}/real_small_r.txt")],
            &wp_drive::ShareOptions {
                expire_days: 1,
                password: None,
                title: String::new(),
            },
        )
        .await
        .expect("创建分享");
    assert!(!share.share_id.is_empty(), "分享应返回内部 id");
    assert!(share.url.contains("pan.wo.cn/s/"), "分享短链：{}", share.url);
    assert!(!share.password.is_empty(), "分享应带提取码");
    let shares = drive.list_shares().await.expect("分享列表");
    assert!(
        shares.iter().any(|s| s.share_id == share.share_id),
        "分享列表应包含新建分享"
    );
    let detail = drive
        .share_info(&share.url, &share.password)
        .await
        .expect("解析分享");
    assert_eq!(detail.files.len(), 1);
    assert_eq!(detail.files[0].name, "real_small_r.txt");
    // 自己的分享不可转存：应给出明确错误（8008）
    let err = drive
        .save_shared(&share.url, &share.password, &dir)
        .await
        .expect_err("转存自己的分享应失败");
    assert!(
        err.to_string().contains("自己的分享") || err.to_string().contains("8008"),
        "错误应说明不能转存自己的分享：{err}"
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

    // 6. 删除 → 回收站 → 恢复 → 再删 → 彻底删除
    let report = drive
        .delete(&[format!("{dir}/real_small_r.txt")])
        .await
        .expect("删除");
    assert!(report.is_ok(), "{report:?}");
    let recycle = drive.recycle_list().await.expect("回收站列表");
    let item = recycle
        .iter()
        .find(|r| r.name == "real_small_r.txt")
        .expect("回收站应出现被删文件");
    let dn = item.id.clone();
    let report = drive
        .recycle_restore(&[dn.clone()])
        .await
        .expect("回收站恢复");
    assert!(report.is_ok(), "{report:?}");
    let _ = drive
        .stat(&format!("{dir}/real_small_r.txt"))
        .await
        .expect("恢复后应存在");
    let report = drive
        .delete(&[format!("{dir}/real_small_r.txt")])
        .await
        .expect("再次删除");
    assert!(report.is_ok(), "{report:?}");
    let recycle = drive.recycle_list().await.expect("回收站列表2");
    let item = recycle
        .iter()
        .find(|r| r.name == "real_small_r.txt")
        .expect("回收站应再次出现被删文件");
    let report = drive
        .recycle_delete(&[item.id.clone()])
        .await
        .expect("彻底删除");
    assert!(report.is_ok(), "{report:?}");

    // 7. 清理临时目录（含 9MB 文件）
    let report = drive.delete(&[dir.clone()]).await.expect("删除临时目录");
    assert!(report.is_ok(), "{report:?}");
    // 临时目录进回收站后彻底删除（按名字找到对应记录）
    if let Ok(items) = drive.recycle_list().await {
        let ids: Vec<String> = items
            .iter()
            .filter(|r| r.name == dir_name)
            .map(|r| r.id.clone())
            .collect();
        if !ids.is_empty() {
            let _ = drive.recycle_delete(&ids).await;
        }
    }
    let _ = drive.logout().await;
    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("真实账号冒烟测试全部通过 ✅");
}
