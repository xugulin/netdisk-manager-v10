//! 真实账号端到端冒烟测试（默认 `#[ignore]`，需要联网 + 真实阿里云盘账号）。
//!
//! 运行方式：
//!
//! ```bash
//! ALIPAN_LOGIN_FILE=/tmp/alipan_login.json cargo test -p wp-drive-alipan --test real_account -- --ignored --nocapture
//! ```
//!
//! `ALIPAN_LOGIN_FILE` 指向 `localStorage.token` 的 JSON（或浏览器登录回传 JSON）；也可以直接
//! 设 `ALIPAN_LOGIN` 为整段 JSON / `access_token=...` / `Bearer ...`。
//!
//! 测试只创建 `alipan_e2e_*` 前缀的临时目录/文件：
//! * 结束时把测试目录删到回收站，并**只按前缀**彻底删除对应回收站条目；
//! * **不会**清空回收站、不会动已有真实文件/其它回收站条目；
//! * 分享能力当前标记为不支持（需 `x-signature` 设备签名），测试只断言 `Unsupported`；
//! * 搜索索引是异步的：新上传文件可能需要数秒才可搜到（测试里轮询等待，最长约 20s）。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit, ShareOptions};

const PREFIX: &str = "alipan_e2e_";

fn login_from_env() -> Option<String> {
    if let Ok(v) = std::env::var("ALIPAN_LOGIN") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    if let Ok(path) = std::env::var("ALIPAN_LOGIN_FILE") {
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

fn sha1_hex(data: &[u8]) -> String {
    wp_net::crypto::sha1_hex(data)
}

/// 风控/限流（`BlockException` / `TooManyRequests`）时退避重试；其它错误直接返回。
async fn retry_rate_limit<F, Fut, T>(mut f: F) -> wp_core::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = wp_core::Result<T>>,
{
    let mut last: Option<wp_core::Error> = None;
    for i in 0..5u64 {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                let msg = format!("{e}");
                if msg.contains("TooManyRequests") || msg.contains("BlockException") || msg.contains("限流") {
                    last = Some(e);
                    let wait = 5 + i * 5;
                    eprintln!("触发限流，等待 {wait}s 后重试（第 {} 次）：{msg}", i + 1);
                    tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                } else {
                    return Err(e);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| wp_core::Error::other("重试耗尽")))
}

/// 清理历史遗留的本测试前缀条目（根目录 + 回收站），不碰其它文件。
async fn cleanup(drive: &dyn Drive) {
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
#[ignore = "需要真实阿里云盘账号（设置 ALIPAN_LOGIN 或 ALIPAN_LOGIN_FILE）且联网；用 --ignored 运行"]
async fn real_account_smoke() {
    let Some(login) = login_from_env() else {
        eprintln!("跳过：未设置 ALIPAN_LOGIN / ALIPAN_LOGIN_FILE");
        return;
    };
    let data_dir: PathBuf = std::env::temp_dir().join(format!(
        "wp-alipan-real-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let drive: Arc<dyn Drive> = wp_drive_alipan::create(DriveInit {
        id: "alipan".into(),
        name: String::new(),
        data_dir: data_dir.clone(),
        threads: 0,
        verbose: false,
    })
    .expect("创建适配器");

    // 0. 能力矩阵核对（分享不支持：需设备签名）
    let caps = drive.caps();
    assert!(caps.mkdir && caps.rename && caps.move_copy && caps.search);
    assert!(caps.upload && caps.download && caps.direct_link);
    assert!(caps.recycle && caps.recycle_list && caps.recycle_restore && caps.recycle_delete);
    assert!(caps.categories);
    assert!(!caps.share && !caps.share_info && !caps.share_save, "分享当前不支持");
    assert!(!caps.cloud_add && !caps.cloud_tasks && !caps.upload_records);

    // 1. 登录 + 账号信息
    let acc = drive.login_cookie(&login).await.expect("登录");
    cleanup(drive.as_ref()).await;
    eprintln!(
        "账号：{}（{}），容量={:?}",
        acc.display_name, acc.user_name, acc.quota
    );
    assert!(!acc.display_name.trim().is_empty(), "展示名不应为空");
    assert!(!acc.user_id.trim().is_empty(), "user_id 不应为空");
    let acc2 = drive.account().await.expect("account");
    assert_eq!(acc.display_name, acc2.display_name);
    assert_eq!(acc.user_id, acc2.user_id);
    let quota = acc.quota.expect("应返回容量（drive_capacity_details）");
    assert!(quota.total > 0, "容量 total 应 > 0");
    assert!(quota.used <= quota.total, "已用不应超过总量");
    assert_eq!(quota.free, quota.total - quota.used, "free 应为 total-used");

    // 2. 临时目录 + 本地测试文件
    let hex = wp_core::util::random_hex(6);
    let dir_name = format!("{PREFIX}{hex}");
    let dir = format!("/{dir_name}");
    let sub = format!("{dir}/sub");
    drive.ensure_dir(&dir).await.expect("建目录");
    drive.ensure_dir(&sub).await.expect("建子目录");
    let local_dir = data_dir.join("本地");
    std::fs::create_dir_all(&local_dir).unwrap();
    let small_local = local_dir.join("alipan_e2e_small.txt");
    let small_body = b"alipan real account smoke test 2026-12-31\nhello alipan.com\n";
    std::fs::write(&small_local, small_body).unwrap();
    let small_sha1 = sha1_hex(small_body);
    eprintln!("测试目录：{dir}，小文件 sha1={small_sha1}");

    // 3. 上传小文件（createWithFolders → PUT → complete）
    let up = UploadOptions::default();
    let e = drive
        .upload(&small_local, &dir, &up, progress())
        .await
        .expect("上传小文件");
    assert_eq!(e.path, format!("{dir}/alipan_e2e_small.txt"));
    assert!(!e.is_dir);
    assert_eq!(e.size, small_body.len() as u64);
    assert!(!e.id.is_empty(), "上传应返回 file_id");
    eprintln!("上传成功：{} id={} size={}", e.path, e.id, e.size);

    // 4. 列表 / stat
    let items = drive.list(&dir).await.expect("列目录");
    let names: Vec<&str> = items.iter().map(|x| x.name.as_str()).collect();
    assert!(names.contains(&"alipan_e2e_small.txt"), "列表应包含刚上传文件：{names:?}");
    assert!(names.contains(&"sub"), "列表应包含子目录：{names:?}");
    let st = drive.stat(&format!("{dir}/alipan_e2e_small.txt")).await.expect("stat");
    assert_eq!(st.id, e.id);
    assert_eq!(st.size, small_body.len() as u64);
    // 文件内容哈希（列表项带 content_hash，用于同名复用判断）
    assert!(
        st.raw
            .as_ref()
            .and_then(|r| r.get("content_hash"))
            .and_then(|v| v.as_str())
            .map(|h| h.eq_ignore_ascii_case(&small_sha1))
            .unwrap_or(false),
        "条目 content_hash 应等于 SHA1"
    );

    // 5. 下载直链 + 下载逐字节校验
    let link = drive
        .direct_link(&format!("{dir}/alipan_e2e_small.txt"))
        .await
        .expect("取直链");
    assert!(link.url.starts_with("https://"), "直链应为 https：{}", link.url);
    assert_eq!(link.size, small_body.len() as u64);
    assert!(link.expire_at.is_some());
    let dl_dir = data_dir.join("下载");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let dl_path = dl_dir.join("small.txt");
    let got = drive
        .download(
            &format!("{dir}/alipan_e2e_small.txt"),
            &dl_path,
            &DownloadOptions::default(),
            progress(),
        )
        .await
        .expect("下载小文件");
    assert_eq!(got, small_body.len() as u64);
    let downloaded = std::fs::read(&dl_path).expect("读取下载结果");
    assert_eq!(downloaded, small_body, "下载内容应逐字节一致");
    eprintln!("下载校验通过：{} 字节 sha1 一致", got);

    // 6. 秒传：同内容换个文件名 → rapid_upload=true（proof 用 md5(token) 偏移）
    let rapid_local = local_dir.join("alipan_e2e_rapid.txt");
    std::fs::write(&rapid_local, small_body).unwrap();
    let rapid = drive
        .upload(&rapid_local, &dir, &up, progress())
        .await
        .expect("秒传上传");
    assert_eq!(rapid.path, format!("{dir}/alipan_e2e_rapid.txt"));
    assert!(!rapid.id.is_empty());
    eprintln!("秒传成功：{} id={}", rapid.path, rapid.id);

    // 7. 多分片 + 续取上传地址（>20 片）：chunk_size=1MiB，21MiB → 21 片
    //    前 20 片由 create 返回 upload_url；第 21 片走 /v2/file/get_upload_url。
    let big_local = local_dir.join("alipan_e2e_big.bin");
    let big_size: usize = 21 * 1024 * 1024 + 3;
    let mut big = Vec::with_capacity(big_size);
    let mut x: u32 = 0x1234_5678;
    while big.len() < big_size {
        // 简单 xorshift，避免全 0 数据
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        big.extend_from_slice(&x.to_le_bytes());
    }
    big.truncate(big_size);
    std::fs::write(&big_local, &big).unwrap();
    let big_sha1 = sha1_hex(&big);
    let up_parts = UploadOptions {
        chunk_size: 1024 * 1024,
        ..UploadOptions::default()
    };
    let big_e = retry_rate_limit(|| async {
        drive.upload(&big_local, &dir, &up_parts, progress()).await
    })
    .await
    .expect("多分片上传（21 片，含 get_upload_url 续取）");
    assert_eq!(big_e.path, format!("{dir}/alipan_e2e_big.bin"));
    assert_eq!(big_e.size, big_size as u64);
    // 下载回来校验 SHA1（分段下载器）
    // 注：21 片连续 PUT 后立刻取直链可能触发风控限流（BlockException: TooManyRequests），
    //     这里退避重试（也验证了适配器对限流的错误映射）。
    let big_dl = dl_dir.join("big.bin");
    let big_dl2 = big_dl.clone();
    let big_path = format!("{dir}/alipan_e2e_big.bin");
    let got_big = retry_rate_limit(|| async {
        drive
            .download(&big_path, &big_dl2, &DownloadOptions::default(), progress())
            .await
    })
    .await
    .expect("下载多分片文件");
    assert_eq!(got_big, big_size as u64);
    let got_big_bytes = std::fs::read(&big_dl).expect("读取多分片下载结果");
    assert_eq!(sha1_hex(&got_big_bytes), big_sha1, "多分片文件下载 SHA1 应一致");
    eprintln!("多分片上传+下载校验通过：{big_size} 字节，21 片");

    // 8. 重命名（风控限流时退避重试）
    let renamed = retry_rate_limit(|| async {
        drive
            .rename(&format!("{dir}/alipan_e2e_small.txt"), "alipan_e2e_renamed.txt")
            .await
    })
    .await
    .expect("重命名");
    assert_eq!(renamed.name, "alipan_e2e_renamed.txt");
    assert_eq!(renamed.path, format!("{dir}/alipan_e2e_renamed.txt"));
    let renamed_path = renamed.path.clone();

    // 9. 复制到子目录 + 移动到根测试目录
    let rep = retry_rate_limit(|| async {
        drive.copy_entries(std::slice::from_ref(&renamed_path), &sub).await
    })
    .await
    .expect("复制");
    assert_eq!(rep.failed, 0, "复制失败：{:?}", rep.errors);
    let sub_items = drive.list(&sub).await.expect("列子目录");
    let copied = sub_items
        .iter()
        .find(|x| x.name == "alipan_e2e_renamed.txt")
        .expect("子目录应出现复制品")
        .clone();
    let rep = retry_rate_limit(|| async {
        drive.move_entries(&[copied.path.clone()], &dir).await
    })
    .await
    .expect("移动");
    assert_eq!(rep.failed, 0, "移动失败：{:?}", rep.errors);
    let dir_items = drive.list(&dir).await.expect("列目录2");
    // 目标目录已有同名（alipan_e2e_renamed.txt）→ 服务端自动改名为 `alipan_e2e_renamed(1).txt`
    let moved = dir_items
        .iter()
        .find(|x| x.name.starts_with("alipan_e2e_renamed") && x.id == copied.id)
        .cloned();
    assert!(moved.is_some(), "移动后的条目应在目标目录：{:?}", dir_items.iter().map(|x| &x.name).collect::<Vec<_>>());
    let moved_path = moved.unwrap().path;

    // 10. 搜索（索引异步：轮询最多 ~20s）
    let mut found = Vec::new();
    for _ in 0..10 {
        found = drive
            .search("alipan_e2e_big", &dir)
            .await
            .expect("搜索");
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    assert!(
        found.iter().any(|x| x.name == "alipan_e2e_big.bin"),
        "搜索应找到多分片文件（索引可能延迟）：{:?}",
        found.iter().map(|x| &x.name).collect::<Vec<_>>()
    );
    let big_found = found.iter().find(|x| x.name == "alipan_e2e_big.bin").unwrap();
    assert!(!big_found.path.is_empty(), "搜索结果应能还原父目录路径");
    assert_eq!(big_found.parent_dir_of_path(), dir);

    // 11. 分类浏览（全盘 category 搜索；只读验证，不要求一定命中测试数据）
    let images = drive.category_list("image").await.expect("分类 image");
    let videos = drive.category_list("video").await.expect("分类 video");
    eprintln!("分类只读验证：image={} 条，video={} 条", images.len(), videos.len());
    // 分类非法值应明确报错
    assert!(drive.category_list("not-a-category").await.is_err());

    // 12. 缩略图：从分类/列表里挑一个带 thumbnail 的图片条目（只读）
    let thumb_candidate = images
        .iter()
        .find(|e| e.thumbnail.is_some())
        .cloned()
        .or_else(|| dir_items.iter().find(|e| e.thumbnail.is_some()).cloned());
    if let Some(c) = thumb_candidate {
        match drive.fetch_thumbnail(&c).await {
            Ok(bytes) => {
                assert!(!bytes.is_empty(), "缩略图不应为空");
                assert!(
                    bytes.starts_with(&[0xFF, 0xD8]) // JPEG
                        || bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) // PNG
                        || bytes.starts_with(b"GIF8")
                        || bytes.starts_with(b"RIFF"), // WEBP
                    "缩略图应是图片字节：{:02X?}",
                    &bytes[..bytes.len().min(4)]
                );
                eprintln!("缩略图验证通过：{} → {} 字节", c.name, bytes.len());
            }
            Err(e) => eprintln!("缩略图获取失败（不阻断）：{e}"),
        }
    } else {
        eprintln!("未找到带 thumbnail 的条目，跳过缩略图验证（只读）");
    }

    // 13. 删除 → 回收站 → 恢复 → 再删 → 彻底删除
    let rep = retry_rate_limit(|| async { drive.delete(&[moved_path.clone()]).await })
        .await
        .expect("删除到回收站");
    assert_eq!(rep.failed, 0, "删除失败：{:?}", rep.errors);
    let mut rec = Vec::new();
    for _ in 0..8 {
        rec = drive.recycle_list().await.expect("回收站列表");
        if rec.iter().any(|r| r.name.starts_with("alipan_e2e_renamed")) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    }
    let rec_entry = rec
        .iter()
        .find(|r| r.name.starts_with("alipan_e2e_renamed"))
        .cloned()
        .expect("回收站应出现刚删除的条目");
    assert!(rec_entry.deleted_at.is_some(), "回收站条目应有 trashed_at");
    let rep = retry_rate_limit(|| async {
        drive.recycle_restore(std::slice::from_ref(&rec_entry.id)).await
    })
    .await
    .expect("恢复");
    assert_eq!(rep.failed, 0, "恢复失败：{:?}", rep.errors);
    let restored = drive.stat(&moved_path).await;
    assert!(restored.is_ok(), "恢复后原路径应存在：{restored:?}");

    // 再删一次并彻底删除（只删自己的前缀条目）
    let _ = retry_rate_limit(|| async { drive.delete(&[moved_path.clone()]).await }).await;
    let mut rec = Vec::new();
    for _ in 0..8 {
        rec = drive.recycle_list().await.expect("回收站列表2");
        if rec.iter().any(|r| r.id == rec_entry.id || r.name.starts_with("alipan_e2e_renamed")) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    }
    let ids: Vec<String> = rec
        .iter()
        .filter(|r| r.name.starts_with("alipan_e2e_renamed"))
        .map(|r| r.id.clone())
        .collect();
    assert!(!ids.is_empty(), "回收站应有待彻底删除的测试条目");
    let rep = retry_rate_limit(|| async { drive.recycle_delete(&ids).await })
        .await
        .expect("彻底删除");
    assert_eq!(rep.failed, 0, "彻底删除失败：{:?}", rep.errors);
    let rec_after = drive.recycle_list().await.expect("回收站列表3");
    assert!(
        !rec_after.iter().any(|r| ids.contains(&r.id)),
        "彻底删除后不应再出现在回收站"
    );

    // 14. 写权限探测（临时目录建→删→彻底删）
    let probe = retry_rate_limit(|| async { drive.write_probe().await })
        .await
        .expect("写权限探测");
    eprintln!("写权限探测：{probe}");

    // 15. 分享：当前标记不支持（403 Forbidden / 需 x-signature），应返回 Unsupported
    let err = drive
        .create_share(&[dir.clone()], &ShareOptions::default())
        .await
        .expect_err("分享应返回 Unsupported");
    assert!(format!("{err}").contains("分享"), "错误应说明分享不支持：{err}");
    let err = drive.list_shares().await.expect_err("分享列表应返回 Unsupported");
    assert!(format!("{err}").contains("分享"), "错误应说明分享不支持：{err}");

    // 16. 清理：整棵测试目录删到回收站 → 按前缀彻底删除回收站条目
    cleanup(drive.as_ref()).await;
    let root = drive.list("/").await.expect("列根目录");
    assert!(
        !root.iter().any(|e| e.name.starts_with(PREFIX)),
        "清理后根目录不应残留测试目录"
    );
    let rec = drive.recycle_list().await.expect("回收站列表4");
    assert!(
        !rec.iter().any(|r| r.name.starts_with(PREFIX)),
        "清理后回收站不应残留测试条目"
    );

    // 17. 退出登录只清本地（不动云端）
    drive.logout().await.expect("logout");
    let err = drive.account().await.expect_err("退出后 account 应要求登录");
    assert!(err.is_auth(), "退出后应为 Auth 错误：{err}");
    eprintln!("全部 E2E 检查通过 ✓");
    let _ = std::fs::remove_dir_all(&data_dir);
}

trait EntryPathExt {
    fn parent_dir_of_path(&self) -> String;
}
impl EntryPathExt for wp_core::model::RemoteEntry {
    fn parent_dir_of_path(&self) -> String {
        wp_core::util::parent_path(&self.path)
    }
}
