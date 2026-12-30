//! 腾讯微云真实账号 E2E（`#[ignore]`，需显式凭据）。
//!
//! 运行方式：
//!
//! ```bash
//! WEIYUN_LOGIN_FILE=/tmp/weiyun_login.txt \
//!   CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_JOBS=4 \
//!   cargo test -p wp-drive-weiyun --test real_account -- --ignored --nocapture
//! ```
//!
//! * 凭据：`WEIYUN_LOGIN`（Cookie 文本 / 浏览器回传 JSON）或 `WEIYUN_LOGIN_FILE`（文件内容）。
//! * 只创建 `weiyun_e2e_<hex>` 前缀的测试目录/文件；结束（含失败）时只清理自己的前缀
//!   （根目录 + 回收站），**绝不**清空用户回收站、不碰用户已有文件。
//! * 覆盖：登录/账号容量、建目录、上传（小文件 / 1.5 MB 多通道 / 0 字节）、列表、stat、
//!   下载（wp-net 下载器 + 直链 FTN5K）、改名、移动、复制不支持、搜索、分类、缩略图、
//!   分享创建/列表/取消、删除→回收站→恢复→彻底删除、写权限探测、清理。

use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};
use wp_drive_weiyun::create;

fn login_text() -> Option<String> {
    if let Ok(p) = std::env::var("WEIYUN_LOGIN_FILE") {
        let p = p.trim();
        if !p.is_empty() {
            match std::fs::read_to_string(p) {
                Ok(s) => {
                    if !s.trim().is_empty() {
                        return Some(s);
                    }
                }
                Err(e) => eprintln!("WEIYUN_LOGIN_FILE 读取失败：{e}"),
            }
        }
    }
    if let Ok(s) = std::env::var("WEIYUN_LOGIN") {
        if !s.trim().is_empty() {
            return Some(s);
        }
    }
    None
}

fn upload_opts(rename_to: Option<&str>) -> UploadOptions {
    UploadOptions {
        rename_to: rename_to.map(|s| s.to_string()),
        chunk_size: 0,
        concurrency: 0,
        skip_guard: false,
    }
}

fn ok_progress() -> wp_core::model::ProgressFn {
    let mut last = 0u64;
    Box::new(move |done, _total| {
        if done >= last {
            last = done;
        }
        true
    })
}

/// 随机字节（避免全是 0 导致校验失真）；用简单 LCG，避免额外依赖。
fn pseudo_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((x >> 33) as u8);
    }
    out
}

async fn wait_stat(drive: &std::sync::Arc<dyn Drive>, path: &str, want_dir: bool) -> bool {
    for i in 0..8 {
        if let Ok(e) = drive.stat(path).await {
            if e.is_dir == want_dir {
                return true;
            }
        }
        if i < 7 {
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn weiyun_e2e_full_flow() {
    let Some(login) = login_text() else {
        eprintln!("SKIP：未提供 WEIYUN_LOGIN / WEIYUN_LOGIN_FILE，跳过真机 E2E");
        return;
    };
    let tag = format!("weiyun_e2e_{}", wp_core::util::random_hex(4));
    let data_dir: PathBuf = std::env::var("WEIYUN_E2E_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join(format!("wp_weiyun_e2e_{tag}")));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive = create(DriveInit {
        id: "weiyun_e2e".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建微云适配器失败");
    let base = format!("/{tag}");
    let sub = format!("{base}/sub");
    let sub2 = format!("{base}/sub2");
    let small_name = format!("{tag}_small.txt");
    let big_name = format!("{tag}_big.bin");
    let zero_name = format!("{tag}_zero.bin");
    let small_path = format!("{base}/{small_name}");
    let big_path = format!("{sub}/{big_name}");
    let zero_path = format!("{base}/{zero_name}");
    let work = data_dir.join("work");
    std::fs::create_dir_all(&work).unwrap();

    let small_bytes = b"hello weiyun e2e\n".repeat(3);
    let big_bytes = pseudo_bytes(1_500_000, 0x5eed);
    let small_local = work.join("small.bin");
    let big_local = work.join("big.bin");
    let zero_local = work.join("zero.bin");
    std::fs::write(&small_local, &small_bytes).unwrap();
    std::fs::write(&big_local, &big_bytes).unwrap();
    std::fs::write(&zero_local, b"").unwrap();

    // 失败也尽量清理：记录本次创建的回收站条目 id
    let mut recycle_ids: Vec<String> = Vec::new();
    let mut created_base = false;

    let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
        // ── 登录 + 账号 ──
        let acc = drive.login_cookie(&login).await?;
        assert!(!acc.user_id.is_empty(), "账号应有 uin：{acc:?}");
        assert!(!acc.display_name.is_empty(), "账号应有昵称：{acc:?}");
        let q = acc.quota.expect("微云应返回容量");
        assert!(q.total > 0 && q.used <= q.total, "容量异常：{q:?}");
        println!(
            "[e2e] 登录成功：昵称={} uin={} 容量={} 会员={:?}",
            acc.display_name,
            acc.user_id,
            q.summary(),
            acc.vip
        );

        // 根目录可列
        let root_list = drive.list("/").await?;
        assert!(
            root_list.iter().all(|e| e.path.starts_with('/')),
            "根目录条目路径应以 / 开头"
        );

        // ── 建目录 ──
        let d1 = drive.ensure_dir(&base).await?;
        created_base = true;
        assert!(d1.is_dir && d1.path == base, "建目录返回：{d1:?}");
        let d2 = drive.ensure_dir(&sub).await?;
        assert!(d2.is_dir && d2.path == sub, "建子目录返回：{d2:?}");
        // 幂等：再 ensure 一次
        let d1b = drive.ensure_dir(&base).await?;
        assert_eq!(d1b.id, d1.id, "重复 ensure_dir 应返回同一 dir_key");
        println!("[e2e] 建目录/幂等 OK：{base}（dir_key={}）", d1.id);

        // ── 上传：小文件 / 1.5MB 多通道 / 0 字节 ──
        let e_small = drive
            .upload(&small_local, &base, &upload_opts(Some(&small_name)), ok_progress())
            .await?;
        assert_eq!(e_small.name, small_name);
        assert_eq!(e_small.size, small_bytes.len() as u64);
        assert!(!e_small.id.is_empty(), "上传应返回 file_id");
        let e_big = drive
            .upload(&big_local, &sub, &upload_opts(Some(&big_name)), ok_progress())
            .await?;
        assert_eq!(e_big.size, big_bytes.len() as u64);
        let e_zero = drive
            .upload(&zero_local, &base, &upload_opts(Some(&zero_name)), ok_progress())
            .await?;
        assert_eq!(e_zero.size, 0, "0 字节文件应为 size 0");
        assert_eq!(drive.stat(&zero_path).await?.size, 0, "0 字节文件 stat 应为 0");
        println!(
            "[e2e] 上传 OK：small={}B big={}B zero={}B（big file_id={}）",
            e_small.size, e_big.size, e_zero.size, e_big.id
        );

        // ── 列表 / stat ──
        let ls = drive.list(&base).await?;
        let names: Vec<&str> = ls.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&small_name.as_str()), "列表缺 small：{names:?}");
        assert!(names.contains(&zero_name.as_str()), "列表缺 zero：{names:?}");
        assert!(names.contains(&"sub"), "列表缺 sub 目录：{names:?}");
        assert!(drive.stat(&small_path).await?.size == small_bytes.len() as u64);
        assert!(drive.stat(&sub).await?.is_dir);
        let not_found = drive.stat(&format!("{base}/no_such_{tag}")).await;
        assert!(not_found.is_err(), "不存在的路径应报错");
        println!("[e2e] 列表/stat OK");

        // ── 直链 + 下载（逐字节校验）──
        let link = drive.direct_link(&small_path).await?;
        assert!(link.url.starts_with("http"), "直链应为 http(s)：{}", link.url);
        assert!(
            link.headers.iter().any(|(k, v)| k == "Cookie" && v.starts_with("FTN5K=")),
            "直链应带 FTN5K Cookie：{:?}",
            link.headers
        );
        let dl_small = work.join("dl_small.bin");
        let mut opts = DownloadOptions::default();
        opts.segments = 1;
        let n = drive
            .download(&small_path, &dl_small, &opts, ok_progress())
            .await?;
        assert_eq!(n, small_bytes.len() as u64);
        assert_eq!(std::fs::read(&dl_small).unwrap(), small_bytes, "小文件下载内容不一致");

        let dl_big = work.join("dl_big.bin");
        let mut opts = DownloadOptions::default();
        opts.segments = 3; // 1.5MB 低于默认 32MB 阈值，走单段；显式保持默认阈值
        let n = drive
            .download(&big_path, &dl_big, &opts, ok_progress())
            .await?;
        assert_eq!(n, big_bytes.len() as u64);
        assert_eq!(std::fs::read(&dl_big).unwrap(), big_bytes, "1.5MB 下载内容不一致");
        // 直链本身可用（带 Cookie Range 取前 64 字节）
        let cli = reqwest::Client::new();
        let mut rb = cli.get(&link.url).header("User-Agent", "Mozilla/5.0");
        for (k, v) in &link.headers {
            rb = rb.header(k, v);
        }
        let r = rb
            .header("Range", "bytes=0-63")
            .send()
            .await
            .map_err(|e| wp_core::Error::network(format!("直链 GET 失败：{e}")))?;
        assert_eq!(r.status().as_u16(), 206, "直链 Range 应返回 206");
        let body = r
            .bytes()
            .await
            .map_err(|e| wp_core::Error::network(format!("直链读取失败：{e}")))?;
        assert_eq!(body.as_ref(), &small_bytes[..64.min(small_bytes.len())]);
        println!("[e2e] 直链/下载 OK（含 Range 206）");

        // ── 改名（文件 + 目录）──
        let small2_name = format!("{tag}_small2.txt");
        let small2_path = format!("{base}/{small2_name}");
        let ren = drive.rename(&small_path, &small2_name).await?;
        assert_eq!(ren.name, small2_name);
        assert_eq!(ren.path, small2_path);
        assert!(wait_stat(&drive, &small2_path, false).await, "改名后新路径应存在");
        assert!(drive.stat(&small_path).await.is_err(), "改名后旧路径应消失");
        let ren_sub = drive.rename(&sub, "sub2").await?;
        assert_eq!(ren_sub.name, "sub2");
        assert_eq!(ren_sub.path, sub2);
        assert!(wait_stat(&drive, &sub2, true).await, "目录改名后应存在");
        println!("[e2e] 改名 OK（文件 + 目录）");

        // ── 移动 ──
        let moved_rep = drive
            .move_entries(&[small2_path.clone()], &sub2)
            .await?;
        assert!(moved_rep.is_ok(), "移动失败：{:?}", moved_rep.errors);
        let moved_path = format!("{sub2}/{small2_name}");
        assert!(wait_stat(&drive, &moved_path, false).await, "移动后新路径应存在");
        assert!(drive.stat(&small2_path).await.is_err(), "移动后旧路径应消失");
        let big2_path = format!("{sub2}/{big_name}");
        assert!(drive.stat(&big2_path).await?.size == big_bytes.len() as u64);
        println!("[e2e] 移动 OK");

        // ── 复制：不支持（如实返回 Unsupported）──
        let copy_err = drive.copy_entries(&[big2_path.clone()], &base).await.unwrap_err();
        let copy_msg = format!("{copy_err}");
        assert!(
            copy_msg.contains("不支持") || copy_msg.contains("复制"),
            "复制应明确报不支持：{copy_msg}"
        );
        println!("[e2e] 复制不支持 OK（{copy_msg}）");

        // ── 搜索（全盘；索引有延迟，未命中只告警）──
        let found = drive.search(&tag, &base).await?;
        assert!(
            found.iter().all(|e| e.path.starts_with(&format!("{base}/")) || e.path == base),
            "按目录过滤后结果应都在 {base} 下：{:?}",
            found.iter().map(|e| &e.path).collect::<Vec<_>>()
        );
        let hit = found.iter().any(|e| e.name.contains(&tag));
        if hit {
            println!("[e2e] 搜索 OK：命中 {} 条（含本次测试文件）", found.len());
        } else {
            println!(
                "[e2e] 搜索接口 OK（retcode 0）：本次刚上传的 {} 暂未进索引（微云索引延迟，命中 {} 条无关结果）",
                tag,
                found.len()
            );
        }
        // 用旧文件关键词验证搜索接口本身能返回数据（只读，不改用户文件）
        let _ = drive.search("apk", "/").await?;
        println!("[e2e] 搜索接口调用 OK");

        // ── 分类 + 缩略图（只读）──
        let other = drive.category_list("other").await?;
        assert!(
            other.iter().all(|e| e.path.starts_with('/')),
            "分类条目应有逻辑路径"
        );
        let images = drive.category_list("image").await?;
        let mut thumb_ok = false;
        for e in images.iter().filter(|e| e.thumbnail.is_some()).take(3) {
            if let Ok(bytes) = drive.fetch_thumbnail(e).await {
                assert!(!bytes.is_empty(), "缩略图不应为空");
                thumb_ok = true;
                println!(
                    "[e2e] 缩略图 OK：{} 字节（{}）",
                    bytes.len(),
                    e.name
                );
                break;
            }
        }
        if !thumb_ok {
            println!("[e2e] 分类 OK；缩略图：图片条目暂无可取缩略图（跳过，不判失败）");
        }
        println!(
            "[e2e] 分类 OK：other={} 条 image={} 条",
            other.len(),
            images.len()
        );

        // ── 分享：创建（带 6 位提取码 + 1 天有效期）/ 列表 / 取消 ──
        let share_opts = ShareOptions {
            expire_days: 1,
            password: Some("abc123".into()),
            title: format!("{tag}_share"),
        };
        let share = drive.create_share(&[big2_path.clone()], &share_opts).await?;
        assert!(!share.share_id.is_empty(), "分享应返回 share_key");
        assert!(
            share.url.contains("share.weiyun.com"),
            "分享链接异常：{}",
            share.url
        );
        assert_eq!(share.password, "abc123", "提取码应回显");
        assert!(share.expire_at.is_some(), "应返回过期时间");
        let shares = drive.list_shares().await?;
        assert!(
            shares.iter().any(|s| s.share_id == share.share_id),
            "分享列表应包含刚创建的分享"
        );
        let rep = drive.cancel_shares(&[share.share_id.clone()]).await?;
        assert!(rep.is_ok(), "取消分享失败：{:?}", rep.errors);
        let shares2 = drive.list_shares().await?;
        assert!(
            !shares2.iter().any(|s| s.share_id == share.share_id),
            "取消后分享列表不应再有该分享"
        );
        println!(
            "[e2e] 分享 OK：{}（密码={} 过期={:?}）→ 已取消",
            share.url, share.password, share.expire_at
        );

        // ── 删除 → 回收站 → 恢复 → 再删 → 彻底删除 ──
        let rep = drive.delete(&[big2_path.clone()]).await?;
        assert!(rep.is_ok(), "删除失败：{:?}", rep.errors);
        assert!(
            drive.stat(&big2_path).await.is_err(),
            "删除后文件不应可见"
        );
        let mut recycled = Vec::new();
        for i in 0..8 {
            let items = drive.recycle_list().await?;
            if let Some(r) = items.iter().find(|r| r.name == big_name) {
                recycled.push(r.clone());
                break;
            }
            if i < 7 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        let recy = recycled.first().expect("删除后回收站应出现测试文件");
        assert!(!recy.is_dir, "回收站条目应为文件");
        assert_eq!(recy.size, big_bytes.len() as u64);
        assert!(recy.deleted_at.is_some(), "回收站条目应有删除时间");
        recycle_ids.push(recy.id.clone());
        println!(
            "[e2e] 删除→回收站 OK：name={} size={} deleted_at={:?}",
            recy.name, recy.size, recy.deleted_at
        );

        // 恢复：微云回收站条目不带原目录信息，适配器统一恢复到个人网盘根 `/`（真机验证）
        let restored_path = format!("/{big_name}");
        let rep = drive.recycle_restore(&[recy.id.clone()]).await?;
        assert!(rep.is_ok(), "恢复失败：{:?}", rep.errors);
        assert!(
            wait_stat(&drive, &restored_path, false).await,
            "恢复后文件应出现在根目录 {restored_path}"
        );
        // 再删一次并彻底删除
        let rep = drive.delete(&[restored_path.clone()]).await?;
        assert!(rep.is_ok(), "再删失败：{:?}", rep.errors);
        let mut recy_id = None;
        for i in 0..8 {
            let items = drive.recycle_list().await?;
            if let Some(r) = items.iter().find(|r| r.name == big_name) {
                recy_id = Some(r.id.clone());
                break;
            }
            if i < 7 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        let recy_id = recy_id.expect("再删后回收站应出现测试文件");
        recycle_ids.push(recy_id.clone());
        let rep = drive.recycle_delete(&[recy_id.clone()]).await?;
        assert!(rep.is_ok(), "彻底删除失败：{:?}", rep.errors);
        let items = drive.recycle_list().await?;
        assert!(
            !items.iter().any(|r| r.id == recy_id),
            "彻底删除后回收站不应再有该条目"
        );
        println!("[e2e] 回收站恢复/彻底删除 OK");

        // ── 写权限探测 ──
        let probe = drive.write_probe().await?;
        assert!(probe.contains("写入正常"), "写探测返回：{probe}");
        let root_after = drive.list("/").await?;
        assert!(
            !root_after.iter().any(|e| e.name.starts_with(".wp_probe_")),
            "写探测后不应残留 .wp_probe_ 目录"
        );
        println!("[e2e] 写权限探测 OK：{probe}");

        Ok::<(), wp_core::Error>(())
    }))
    .await;

    // ── 清理：只删自己的前缀（根目录 + 回收站）；即使流程中途 panic/失败也会执行 ──
    let mut cleanup_errors: Vec<String> = Vec::new();
    // 1) 根目录里以 tag 开头的目录/文件
    match drive.list("/").await {
        Ok(items) => {
            let ours: Vec<String> = items
                .iter()
                .filter(|e| e.name.starts_with(&tag))
                .map(|e| e.path.clone())
                .collect();
            if !ours.is_empty() {
                match drive.delete(&ours).await {
                    Ok(r) if r.is_ok() => println!("[e2e] 清理根目录测试项：{} 项", r.ok),
                    Ok(r) => cleanup_errors.push(format!("删除根目录测试项部分失败：{:?}", r.errors)),
                    Err(e) => cleanup_errors.push(format!("删除根目录测试项失败：{e}")),
                }
            }
        }
        Err(e) => cleanup_errors.push(format!("清理时列根目录失败：{e}")),
    }
    // 2) 回收站里属于本次测试的条目（tag 前缀 / .wp_probe_ / 记录的 id）
    for i in 0..6 {
        let items = match drive.recycle_list().await {
            Ok(v) => v,
            Err(e) => {
                cleanup_errors.push(format!("清理时列回收站失败：{e}"));
                break;
            }
        };
        let ours: Vec<String> = items
            .iter()
            .filter(|r| {
                r.name.starts_with(&tag)
                    || r.name.starts_with(".wp_probe_")
                    || recycle_ids.contains(&r.id)
            })
            .map(|r| r.id.clone())
            .collect();
        if ours.is_empty() {
            break;
        }
        match drive.recycle_delete(&ours).await {
            Ok(r) => {
                if !r.is_ok() {
                    cleanup_errors.push(format!("彻底删除回收站测试项部分失败：{:?}", r.errors));
                }
            }
            Err(e) => cleanup_errors.push(format!("彻底删除回收站测试项失败：{e}")),
        }
        if i < 5 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    // 3) 最终确认没有残留
    match drive.list("/").await {
        Ok(items) => {
            let left: Vec<&str> = items
                .iter()
                .filter(|e| e.name.starts_with(&tag))
                .map(|e| e.name.as_str())
                .collect();
            if !left.is_empty() {
                cleanup_errors.push(format!("根目录仍有残留：{left:?}"));
            }
        }
        Err(e) => cleanup_errors.push(format!("清理后列根目录失败：{e}")),
    }
    match drive.recycle_list().await {
        Ok(items) => {
            let left: Vec<&str> = items
                .iter()
                .filter(|r| r.name.starts_with(&tag) || r.name.starts_with(".wp_probe_"))
                .map(|r| r.name.as_str())
                .collect();
            if !left.is_empty() {
                cleanup_errors.push(format!("回收站仍有残留：{left:?}"));
            }
        }
        Err(e) => cleanup_errors.push(format!("清理后列回收站失败：{e}")),
    }
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = created_base;

    let failure: Option<String> = match outcome {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("{e}")),
        Err(p) => Some(if let Some(s) = p.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = p.downcast_ref::<String>() {
            s.clone()
        } else {
            "未知 panic".to_string()
        }),
    };
    if let Some(msg) = failure {
        panic!("微云 E2E 失败：{msg}；清理问题：{cleanup_errors:?}");
    }
    assert!(
        cleanup_errors.is_empty(),
        "微云 E2E 通过但清理有问题：{cleanup_errors:?}"
    );
    println!("[e2e] 全部通过并已清理（前缀 {tag}）");
}

/// 仅验证登录 + 账号（不写云端数据），供快速冒烟。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn weiyun_e2e_account_only() {
    let Some(login) = login_text() else {
        eprintln!("SKIP：未提供 WEIYUN_LOGIN / WEIYUN_LOGIN_FILE");
        return;
    };
    let data_dir = std::env::temp_dir().join(format!(
        "wp_weiyun_e2e_acc_{}_{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let drive = create(DriveInit {
        id: "weiyun_e2e".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .unwrap();
    let acc = drive.login_cookie(&login).await.expect("微云登录失败");
    assert!(!acc.user_id.is_empty());
    let q = acc.quota.expect("应有容量");
    assert!(q.total > 0);
    // 重新加载会话（持久化）后再取账号，验证本地会话可用
    drop(drive);
    let drive2 = create(DriveInit {
        id: "weiyun_e2e".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .unwrap();
    let acc2 = drive2.account().await.expect("持久化会话应仍可登录");
    assert_eq!(acc2.user_id, acc.user_id);
    println!(
        "[e2e] 账号冒烟 OK：{}（{}）容量 {}",
        acc2.display_name,
        acc2.user_id,
        q.summary()
    );
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// 纯本地：解析登录文本（不需要网络/凭据文件），验证凭据格式解析链路。
#[test]
fn weiyun_login_parse_local() {
    let text = "uin=10001; wy_uf=2; weiyun_wx_openid=o_fake; weiyun_wx_access_token=1_fake; wyctoken=1234567890";
    let (gtk, lt) = wp_drive_weiyun::parse_login_text(text).unwrap();
    assert_eq!(gtk, "1234567890");
    assert_eq!(lt, "weixin_openid");
    // JSON 回传格式（内置浏览器 poll 的产物）
    let j = json!({"source": "weiyun", "cookie": text, "uin": "10001"}).to_string();
    let (gtk2, lt2) = wp_drive_weiyun::parse_login_text(&j).unwrap();
    assert_eq!(gtk2, gtk);
    assert_eq!(lt2, lt);
    assert!(wp_drive_weiyun::parse_login_text("").is_err());
}
