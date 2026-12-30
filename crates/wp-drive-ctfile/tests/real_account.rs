//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实城通网盘账号）。
//!
//! 运行方式：
//!
//! ```bash
//! CTFILE_LOGIN_FILE=/tmp/ctfile_login.txt \
//!   cargo test -p wp-drive-ctfile --test real_account -- --ignored --nocapture
//! # 或直接传 Cookie 文本 / ctfile_session：
//! CTFILE_LOGIN='ctfile_session=...; ct_uid=...' cargo test -p wp-drive-ctfile --test real_account -- --ignored --nocapture
//! ```
//!
//! 可选：`CTFILE_E2E_SHARE=1` 时额外验证「创建分享链接」（城通网页端无取消分享接口，
//! 分享链接指向的测试文件随后会被删除，链接随之失效；默认跳过以免留下分享记录）。
//!
//! 测试只创建 `ctfile_e2e_*` 前缀的临时目录/文件；结束时先删除到回收站，再**按 id 精确**
//! 彻底删除自己的条目；不会清空回收站里其它条目，也不会动用户已有文件。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "ctfile_e2e_";
const PROBE_PREFIX: &str = "ctfile_write_probe_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("CTFILE_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("CTFILE_LOGIN_FILE") {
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
async fn cleanup(drive: &dyn Drive, only_dir: Option<&str>) {
    if let Ok(root) = drive.list("/").await {
        let paths: Vec<String> = root
            .iter()
            .filter(|e| match only_dir {
                Some(d) => e.path == d,
                None => e.name.starts_with(PREFIX) || e.name.starts_with(PROBE_PREFIX),
            })
            .map(|e| e.path.clone())
            .collect();
        if !paths.is_empty() {
            eprintln!("清理根目录遗留：{paths:?}");
            let _ = drive.delete(&paths).await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }
    if let Ok(items) = drive.recycle_list().await {
        let ids: Vec<String> = items
            .iter()
            .filter(|r| {
                r.name.starts_with(PREFIX)
                    || r.name.starts_with(PROBE_PREFIX)
                    || only_dir.map(|d| r.id == d).unwrap_or(false)
            })
            .map(|r| r.id.clone())
            .collect();
        if !ids.is_empty() {
            eprintln!("彻底删除回收站遗留：{} 项", ids.len());
            let _ = drive.recycle_delete(&ids).await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }
}

/// 等待 1.1 秒（城通写操作约 1 秒 1 次的频率限制）。
async fn tick() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

#[tokio::test]
#[ignore = "需要真实城通网盘账号（设置 CTFILE_LOGIN 或 CTFILE_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 CTFILE_LOGIN / CTFILE_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-ctfile-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_ctfile::create(DriveInit {
        id: "ctfile".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建适配器");

    // 1. 登录 + 账号信息
    let acc = drive.login_cookie(&login).await.expect("登录");
    eprintln!(
        "账号（脱敏）：{} / user_id 长度={} / 等级={} / 容量={:?}",
        acc.display_name,
        acc.user_id.len(),
        acc.vip,
        acc.quota.as_ref().map(|q| (q.used, q.total))
    );
    assert!(!acc.display_name.trim().is_empty());
    assert!(!acc.user_id.trim().is_empty());
    let quota = acc.quota.expect("应返回容量");
    assert!(quota.total > 0, "容量 total 应 > 0");
    assert!(quota.used <= quota.total, "已用不应超过总量");
    let is_vip = acc
        .extra
        .get("isVip")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let acc2 = drive.account().await.expect("account");
    assert_eq!(acc.display_name, acc2.display_name);
    assert_eq!(acc.user_id, acc2.user_id);

    // 0. 清掉上次失败遗留的测试前缀条目（只动本测试前缀）
    cleanup(drive.as_ref(), None).await;

    // 2. 临时目录
    let hex = wp_core::util::random_hex(4);
    let dir_name = format!("{PREFIX}{hex}");
    let dir = format!("/{dir_name}");
    let sub = format!("{dir}/sub");
    let sub2 = format!("{dir}/sub2");

    let made = drive.ensure_dir(&sub).await.expect("递归建目录");
    assert!(made.is_dir);
    // 幂等：再次 ensure_dir 返回同一 id
    let again = drive.ensure_dir(&sub).await.expect("重复 ensure_dir");
    assert_eq!(made.id, again.id, "重复建目录应返回同一目录 id");
    tick().await;

    let root = drive.list("/").await.expect("列根目录");
    let d_entry = root
        .iter()
        .find(|e| e.name == dir_name)
        .unwrap_or_else(|| panic!("根目录未找到测试目录 {dir_name}"))
        .clone();
    assert!(d_entry.is_dir);
    assert!(d_entry.id.starts_with('d'));
    let st = drive.stat(&dir).await.expect("stat 测试目录");
    assert!(st.is_dir);
    assert_eq!(st.id, d_entry.id);
    let missing = drive.stat("/ctfile_e2e_no_such_dir_zzz").await;
    assert!(missing.is_err(), "不存在的路径应报错");
    eprintln!("✓ 建目录 / 幂等 / list / stat / 不存在路径");

    // 3. 上传：普通文本
    let tmp = data_dir.join("local");
    std::fs::create_dir_all(&tmp).unwrap();
    let text_bytes: Vec<u8> = (0..2048u32).map(|i| (i % 251) as u8).collect();
    let text_path = tmp.join("a.txt");
    std::fs::write(&text_path, &text_bytes).unwrap();
    let up_opts = UploadOptions {
        rename_to: None,
        chunk_size: 0,
        concurrency: 0,
        skip_guard: true,
    };
    let prog_events: Arc<Mutex<Vec<(u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let pe = prog_events.clone();
    let e1 = drive
        .upload(
            &text_path,
            &dir,
            &up_opts,
            Box::new(move |done, total| {
                pe.lock().unwrap_or_else(|e| e.into_inner()).push((done, total));
                true
            }),
        )
        .await
        .expect("上传 a.txt");
    assert!(!e1.is_dir);
    assert!(e1.id.starts_with('f'), "上传条目 fid 应以 f 开头：{}", e1.id);
    assert_eq!(e1.name, "a.txt");
    assert_eq!(e1.size, text_bytes.len() as u64);
    assert!(
        !prog_events.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "上传应有进度回调"
    );
    tick().await;

    // 3b. 同名同内容 → 复用同一 fid（不重复上传）
    let e1b = drive
        .upload(&text_path, &dir, &up_opts, progress())
        .await
        .expect("同名同内容上传");
    assert_eq!(e1b.id, e1.id, "同名同内容应复用同一条目");
    let ldir = drive.list(&dir).await.expect("列测试目录");
    assert_eq!(
        ldir.iter().filter(|e| e.name == "a.txt").count(),
        1,
        "同名同内容不应产生重复文件"
    );

    // 3c. 同名不同内容 → 覆盖：旧文件进回收站，新文件保持原名
    let text2: Vec<u8> = b"ctfile e2e overwrite content\n".repeat(10);
    let text_path2 = tmp.join("a2.txt");
    std::fs::write(&text_path2, &text2).unwrap();
    let old_fid = e1.id.clone();
    let e1c = drive
        .upload(
            &text_path2,
            &dir,
            &UploadOptions {
                rename_to: Some("a.txt".into()),
                ..up_opts.clone()
            },
            progress(),
        )
        .await
        .expect("覆盖上传 a.txt");
    assert_ne!(e1c.id, old_fid, "覆盖上传应生成新 fid");
    assert_eq!(e1c.name, "a.txt");
    assert_eq!(e1c.size, text2.len() as u64);
    tick().await;
    let trash = drive.recycle_list().await.expect("回收站列表");
    let old_in_trash = trash.iter().find(|r| r.id == old_fid);
    assert!(old_in_trash.is_some(), "同名旧文件应进入回收站");
    let rep = drive
        .recycle_delete(&[old_fid.clone()])
        .await
        .expect("彻底删除被覆盖的旧文件");
    assert_eq!(rep.failed, 0, "彻底删除旧文件失败：{:?}", rep.errors);
    tick().await;
    eprintln!("✓ 上传 / 同名复用 / 同名覆盖 → 旧文件进回收站 → 精确彻底删除");

    // 4. 上传：0 字节 —— 真机确认服务端拒绝（api.upload.invalid_file_params），应明确报错
    let empty_path = tmp.join("empty.bin");
    std::fs::write(&empty_path, b"").unwrap();
    let empty_res = drive.upload(&empty_path, &dir, &up_opts, progress()).await;
    match empty_res {
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains("0 字节") || msg.contains("不支持"),
                "0 字节上传应明确报错：{msg}"
            );
            eprintln!("✓ 0 字节文件被服务端拒绝 → 适配器明确报错");
        }
        Ok(e) => panic!("城通服务端拒绝 0 字节上传，适配器不应成功：{e:?}"),
    }
    assert!(
        !drive
            .list(&dir)
            .await
            .unwrap_or_default()
            .iter()
            .any(|e| e.name == "empty.bin"),
        "0 字节文件不应出现在目录中"
    );

    // 5. 上传：多分片（2.5 MB，分片 1 MB → 3 片）
    let big_len = 2_500_000usize;
    let big: Vec<u8> = (0..big_len).map(|i| ((i * 37 + 11) % 253) as u8).collect();
    let big_path = tmp.join("big.bin");
    std::fs::write(&big_path, &big).unwrap();
    let big_md5 = {
        use md5::{Digest, Md5};
        let mut h = Md5::new();
        h.update(&big);
        format!("{:x}", h.finalize())
    };
    let big_prog: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let bp = big_prog.clone();
    let big_total = big_len as u64;
    let e_big = drive
        .upload(
            &big_path,
            &dir,
            &UploadOptions {
                rename_to: None,
                chunk_size: 1024 * 1024,
                concurrency: 0,
                skip_guard: true,
            },
            Box::new(move |done, total| {
                assert_eq!(total, big_total);
                bp.lock().unwrap_or_else(|e| e.into_inner()).push(done);
                true
            }),
        )
        .await
        .expect("上传多分片大文件");
    assert_eq!(e_big.size, big_len as u64);
    let big_prog = big_prog.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(
        big_prog.windows(2).all(|w| w[1] >= w[0]),
        "上传进度应单调不回退：{big_prog:?}"
    );
    assert!(
        big_prog.len() >= 3,
        "2.5MB/1MB 分片应至少有 3 次进度回调：{big_prog:?}"
    );
    tick().await;
    eprintln!("✓ 上传多分片文件（{:?} 进度点）", big_prog.len());

    // 6. 上传小 PNG → 缩略图（服务端异步生成，多等一会）
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAIAAAD8GO2jAAAAKElEQVR4nO3NsQ0AAAzCMP5/un0CNkuZ41wybXsHAAAAAAAAAAAAxR4yw/wuPL6QkAAAAABJRU5ErkJggg==";
    use base64::Engine as _;
    let png = base64::engine::general_purpose::STANDARD
        .decode(png_b64)
        .expect("png base64");
    let png_path = tmp.join("pic.png");
    std::fs::write(&png_path, &png).unwrap();
    let e_png = drive
        .upload(&png_path, &dir, &up_opts, progress())
        .await
        .expect("上传 PNG");
    assert_eq!(e_png.size, png.len() as u64);
    tick().await;
    let mut thumb_ok = false;
    for _ in 0..10 {
        let items = drive.list(&dir).await.unwrap_or_default();
        if let Some(e) = items.into_iter().find(|e| e.name == "pic.png") {
            if e.thumbnail.is_some() {
                match drive.fetch_thumbnail(&e).await {
                    Ok(bytes) => {
                        assert!(!bytes.is_empty(), "缩略图不应为空");
                        thumb_ok = true;
                        eprintln!("✓ 缩略图：{} 字节", bytes.len());
                        break;
                    }
                    Err(err) => {
                        eprintln!("缩略图下载失败（稍后重试）：{err}");
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    if !thumb_ok {
        eprintln!("⚠ 缩略图未在等待窗口内生成（服务端异步），不判失败");
    }

    // 7. 搜索（全盘 + 目录内）
    //    城通搜索索引是异步的：新创建的条目在数分钟内可能查不到（真机观察：探测时旧目录
    //    创建约 2~4 分钟后可命中；E2E 刚创建后立即搜索可能为 0）。因此这里轮询等待索引；
    //    若等待窗口内仍未入索引，只断言「接口调用成功」并告警，不把索引延迟误判为失败。
    let mut all: Vec<wp_core::model::RemoteEntry> = Vec::new();
    let mut scoped: Vec<wp_core::model::RemoteEntry> = Vec::new();
    let mut indexed = false;
    for attempt in 0..20 {
        all = drive.search(&dir_name, "/").await.expect("全盘搜索接口");
        scoped = drive.search("a.txt", &dir).await.expect("目录内搜索接口");
        if all.iter().any(|e| e.name == dir_name && e.is_dir) {
            indexed = true;
            break;
        }
        if attempt == 0 {
            eprintln!("… 搜索索引尚未命中（新条目异步入索引），轮询等待（最多约 60 秒）");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    if indexed {
        assert!(
            scoped.iter().any(|e| e.name == "a.txt"),
            "目录内搜索应能找到 a.txt：{scoped:?}"
        );
        assert!(
            scoped.iter().all(|e| e.path.starts_with(&format!("{dir}/"))),
            "目录内搜索的路径应位于该目录下：{scoped:?}"
        );
        eprintln!("✓ 搜索（全盘 {} 项 / 目录内 {} 项）", all.len(), scoped.len());
    } else {
        eprintln!(
            "⚠ 搜索接口调用成功，但新条目在等待窗口内未入索引（索引异步/延迟），\
             跳过命中断言（旧条目命中已在探测阶段真机验证）"
        );
    }

    // 8. 下载（小文件 + 多分片大文件 + Range 206）
    let dl_path = tmp.join("dl_a.txt");
    let got = drive
        .download(&format!("{dir}/a.txt"), &dl_path, &DownloadOptions::default(), progress())
        .await
        .expect("下载 a.txt");
    assert_eq!(got, text2.len() as u64);
    assert_eq!(std::fs::read(&dl_path).unwrap(), text2, "下载内容应与上传一致");
    tick().await;

    let big_dl = tmp.join("dl_big.bin");
    let got_big = drive
        .download(&format!("{dir}/big.bin"), &big_dl, &DownloadOptions::default(), progress())
        .await
        .expect("下载 big.bin");
    assert_eq!(got_big, big_len as u64);
    let got_md5 = {
        use md5::{Digest, Md5};
        let mut h = Md5::new();
        h.update(std::fs::read(&big_dl).unwrap());
        format!("{:x}", h.finalize())
    };
    assert_eq!(got_md5, big_md5, "大文件下载内容 MD5 应与上传一致");

    // 直链（签名 URL）+ Range 206
    let link = drive.direct_link(&format!("{dir}/a.txt")).await.expect("取直链");
    assert!(link.url.starts_with("http"), "直链应为 http(s)：{}", link.url);
    assert_eq!(link.size, text2.len() as u64);
    assert!(link.expire_at.is_some(), "直链应带过期时间");
    let mut req = reqwest::Client::new().get(&link.url).header("Range", "bytes=0-15");
    for (k, v) in &link.headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.expect("直链 GET");
    assert_eq!(resp.status().as_u16(), 206, "直链应支持 Range/206");
    let part = resp.bytes().await.expect("读取 Range 响应");
    assert_eq!(&part[..], &text2[..16], "Range 前 16 字节应与源文件一致");
    eprintln!("✓ 下载小文件 / 大文件（MD5 一致）/ 直链 Range 206");

    // 9. 重命名文件 + 重命名目录
    tick().await;
    let renamed = drive.rename(&format!("{dir}/a.txt"), "b.txt").await.expect("重命名");
    assert_eq!(renamed.name, "b.txt");
    assert_eq!(renamed.path, format!("{dir}/b.txt"));
    let old_stat = drive.stat(&format!("{dir}/a.txt")).await;
    assert!(old_stat.is_err(), "重命名后旧路径应不存在");
    tick().await;
    let renamed_sub = drive.rename(&sub, "sub2").await.expect("重命名目录");
    assert_eq!(renamed_sub.name, "sub2");
    let st_sub2 = drive.stat(&sub2).await.expect("重命名后的目录应存在");
    assert!(st_sub2.is_dir);
    tick().await;
    eprintln!("✓ 重命名文件 / 目录");

    // 10. 移动：b.txt → sub2
    let mv = drive
        .move_entries(&[format!("{dir}/b.txt")], &sub2)
        .await
        .expect("移动 b.txt");
    assert_eq!(mv.failed, 0, "移动失败：{:?}", mv.errors);
    tick().await;
    let sub_items = drive.list(&sub2).await.expect("列 sub2");
    assert!(
        sub_items.iter().any(|e| e.name == "b.txt"),
        "移动后 sub2 应包含 b.txt：{sub_items:?}"
    );
    assert!(
        !drive.list(&dir).await.unwrap_or_default().iter().any(|e| e.name == "b.txt"),
        "移动后原目录不应再有 b.txt"
    );
    eprintln!("✓ 移动文件到子目录");

    // 11. 复制：免费账号仅会员可用（upgrade_required）；会员账号可成功
    tick().await;
    let cp = drive
        .copy_entries(&[format!("{sub2}/b.txt")], &dir)
        .await;
    match cp {
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains("会员") || msg.contains("不支持"),
                "免费账号复制应明确提示会员限制：{msg}"
            );
            assert!(!is_vip || msg.contains("会员"), "VIP 账号复制失败应给出原因：{msg}");
            eprintln!("✓ 复制受限（{}）：{msg}", if is_vip { "VIP 仍失败" } else { "免费账号仅会员" });
        }
        Ok(rep) => {
            assert!(is_vip, "免费账号复制不应成功：{rep:?}");
            assert_eq!(rep.failed, 0, "VIP 复制失败：{:?}", rep.errors);
            tick().await;
            let items = drive.list(&dir).await.unwrap_or_default();
            assert!(items.iter().any(|e| e.name == "b.txt"), "复制后目标目录应有 b.txt");
            // 清理复制出来的副本（只删目标目录里那份；子目录里的原件保留到整体清理）
            let _ = drive.delete(&[format!("{dir}/b.txt")]).await;
            tick().await;
            eprintln!("✓ 复制成功（VIP）并清理副本");
        }
    }

    // 12. 分享创建（可选；城通网页端无取消分享接口）
    if std::env::var("CTFILE_E2E_SHARE").as_deref() == Ok("1") {
        tick().await;
        let share = drive
            .create_share(
                &[format!("{sub2}/b.txt")],
                &ShareOptions {
                    expire_days: 0,
                    password: None,
                    title: "ctfile_e2e_share".into(),
                },
            )
            .await
            .expect("创建分享");
        assert!(share.url.starts_with("https://"), "分享链接应为 https：{}", share.url);
        assert!(!share.password.is_empty(), "城通分享应返回提取码");
        assert_eq!(share.title, "ctfile_e2e_share");
        eprintln!(
            "✓ 创建分享：{} 条链接，提取码长度={}（分享链接指向测试文件，稍后随文件删除失效）",
            share.url.lines().count(),
            share.password.len()
        );
    } else {
        eprintln!("- 跳过分享创建（设 CTFILE_E2E_SHARE=1 可验证；网页端无取消分享接口）");
    }

    // 13. 写权限探测（临时建→删→彻底清理，不留残留）
    tick().await;
    let probe = drive.write_probe().await.expect("write_probe");
    assert!(probe.contains("ctfile_write_probe_"), "探测结果应说明临时目录名：{probe}");
    eprintln!("✓ 写权限探测：{probe}");
    tokio::time::sleep(Duration::from_millis(800)).await;

    // 14. 清理：删除测试目录 → 回收站 → 精确彻底删除本测试前缀条目
    cleanup(drive.as_ref(), Some(&dir)).await;
    // delete 只传了目录路径；回收站里目录内条目可能单独出现，按前缀再清一遍
    cleanup(drive.as_ref(), None).await;
    tokio::time::sleep(Duration::from_millis(800)).await;

    let root_after = drive.list("/").await.expect("清理后列根目录");
    assert!(
        !root_after
            .iter()
            .any(|e| e.name.starts_with(PREFIX) || e.name.starts_with(PROBE_PREFIX)),
        "清理后根目录不应残留测试前缀：{root_after:?}"
    );
    let trash_after = drive.recycle_list().await.unwrap_or_default();
    assert!(
        !trash_after
            .iter()
            .any(|r| r.name.starts_with(PREFIX) || r.name.starts_with(PROBE_PREFIX)),
        "清理后回收站不应残留测试前缀：{trash_after:?}"
    );
    eprintln!("✓ 清理完成：根目录 / 回收站无 ctfile_e2e_* / ctfile_write_probe_* 残留");

    // 15. 退出登录只清本地
    drive.logout().await.expect("退出登录");
    let after = drive.account().await;
    assert!(matches!(after, Err(wp_core::Error::Auth(_))), "退出后应提示需要登录");
    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("✓ 退出登录（只清本地）");
}
