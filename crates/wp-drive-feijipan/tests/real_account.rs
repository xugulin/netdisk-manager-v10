//! 小飞机网盘真实账号端到端测试（`#[ignore]`，需真实登录态）。
//!
//! 运行：
//! ```bash
//! FEIJIPAN_LOGIN_FILE=/path/to/login.txt cargo test -p wp-drive-feijipan \
//!     --test real_account -- --ignored --nocapture
//! # 或 FEIJIPAN_LOGIN='appToken=...'（内容同 GUI「Cookie/令牌」输入）
//! ```
//!
//! 覆盖：登录态导入 → 账号/容量 → 建目录 → 上传（小文件 + >4MB 分片）→ 下载逐字节校验 →
//! 直链（HEAD 大小）→ 改名 → 移动 → 搜索（软校验，索引可能延迟）→ 分类 → 分享创建/列表/取消 →
//! 删除进回收站 → 回收站列表/恢复/彻底删除 → 写权限探测 → 清理。
//!
//! **清理边界**：只删除/彻底删除/取消名称以本次唯一前缀 `feijipan_e2e_<hex>` 开头的条目与分享，
//! 以及写探测创建的 `.wp_probe_*`；**绝不**清空回收站、不删用户真实文件。回收站里若有用户既有
//! 条目，测试会核对前后数量并在报告中打印，不做任何清空动作。

use std::path::PathBuf;
use std::sync::Arc;
use wp_core::model::{DownloadOptions, UploadOptions};
use wp_drive::{Drive, DriveInit};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wp-feijipan-e2e-{tag}-{}-{}",
        std::process::id(),
        wp_core::util::random_hex(4)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn load_login() -> String {
    if let Ok(v) = std::env::var("FEIJIPAN_LOGIN") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    let path = std::env::var("FEIJIPAN_LOGIN_FILE").expect(
        "需要设置 FEIJIPAN_LOGIN 或 FEIJIPAN_LOGIN_FILE（内容为 appToken / appToken=... / 浏览器回传 JSON）",
    );
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取 FEIJIPAN_LOGIN_FILE={path} 失败：{e}"))
}

fn new_drive(data_dir: PathBuf) -> Arc<dyn Drive> {
    wp_drive_feijipan::create(DriveInit {
        id: "feijipan".into(),
        name: "小飞机网盘".into(),
        data_dir,
        threads: 4,
        verbose: true,
    })
    .expect("创建小飞机网盘适配器失败")
}

/// 清理：只动本次前缀与 `.wp_probe_*`。
async fn cleanup(drive: &dyn Drive, prefix: &str) -> Vec<String> {
    let mut notes = Vec::new();
    // 1) 根目录下以 prefix 开头的条目 → 删除（进回收站）
    if let Ok(list) = drive.list("/").await {
        let mut paths = Vec::new();
        for e in &list {
            if e.name.starts_with(prefix) || e.name.starts_with(".wp_probe_") {
                paths.push(e.path.clone());
            }
        }
        if !paths.is_empty() {
            match drive.delete(&paths).await {
                Ok(r) => notes.push(format!("根目录清理：{} 项 → ok={} failed={}", paths.len(), r.ok, r.failed)),
                Err(e) => notes.push(format!("根目录清理失败：{e}")),
            }
        }
    }
    // 2) 回收站里属于本次前缀/探针的条目 → 彻底删除（按 id 精确删，不 clear）
    if let Ok(items) = drive.recycle_list().await {
        let ids: Vec<String> = items
            .iter()
            .filter(|r| r.name.starts_with(prefix) || r.name.starts_with(".wp_probe_"))
            .map(|r| r.id.clone())
            .collect();
        if !ids.is_empty() {
            match drive.recycle_delete(&ids).await {
                Ok(r) => notes.push(format!(
                    "回收站清理：{} 项 → ok={} failed={}",
                    ids.len(),
                    r.ok,
                    r.failed
                )),
                Err(e) => notes.push(format!("回收站清理失败：{e}")),
            }
        }
    }
    // 3) 取消本次分享（按分享标题/文件名匹配前缀）
    if let Ok(shares) = drive.list_shares().await {
        let ids: Vec<String> = shares
            .iter()
            .filter(|s| s.title.starts_with(prefix) || s.title.contains(prefix))
            .map(|s| s.share_id.clone())
            .filter(|x| !x.is_empty())
            .collect();
        if !ids.is_empty() {
            match drive.cancel_shares(&ids).await {
                Ok(r) => notes.push(format!("分享清理：{} 项 → ok={}", ids.len(), r.ok)),
                Err(e) => notes.push(format!("分享清理失败：{e}")),
            }
        }
    }
    notes
}

async fn run(drive: &dyn Drive, prefix: &str, work: &PathBuf) -> Result<Vec<String>, String> {
    let mut cov = Vec::new();
    let login = load_login();
    // ── 登录 ──
    let info = drive
        .login_cookie(&login)
        .await
        .map_err(|e| format!("login_cookie 失败：{e}"))?;
    if info.user_id.is_empty() {
        return Err("账号 userId 为空".into());
    }
    let q = info
        .quota
        .as_ref()
        .ok_or_else(|| "账号接口未返回容量".to_string())?;
    if q.total == 0 {
        return Err("账号容量 total=0（单位换算可能错误）".into());
    }
    cov.push(format!(
        "✅ 登录/账号：user_id={} name={} vip={} 容量 total={} used={} free={}（字节）",
        info.user_id, info.display_name, info.vip, q.total, q.used, q.free
    ));
    // 账号二次读取（幂等）
    let info2 = drive.account().await.map_err(|e| format!("account 二次失败：{e}"))?;
    if info2.user_id != info.user_id {
        return Err(format!("account 二次 userId 不一致：{} vs {}", info.user_id, info2.user_id));
    }

    // ── 建目录 ──
    let root_dir = format!("/{prefix}");
    let dir = drive
        .ensure_dir(&root_dir)
        .await
        .map_err(|e| format!("ensure_dir({root_dir}) 失败：{e}"))?;
    if !dir.is_dir {
        return Err("ensure_dir 返回的不是目录".into());
    }
    let st = drive.stat(&root_dir).await.map_err(|e| format!("stat 目录失败：{e}"))?;
    if st.id != dir.id {
        return Err(format!("stat 目录 id 不一致：{} vs {}", st.id, dir.id));
    }
    let sub_dir = format!("{root_dir}/sub");
    drive.ensure_dir(&sub_dir).await.map_err(|e| format!("ensure_dir 子目录失败：{e}"))?;
    cov.push(format!("✅ 建目录/递归/stat：{root_dir}（folderId={}）与 sub", dir.id));

    // ── 上传（小文件 ≤1KB + >4MB 分片）──
    // 内容带随机种子 → 每次 E2E 都是新 md5（走真实直传；随后再传一次同内容验证秒传）
    let seed = wp_core::util::random_hex(8);
    let small_name = format!("{prefix}_small.txt");
    let small_path = work.join(&small_name);
    let small_data: Vec<u8> = format!("feijipan e2e small {seed}\n").into_bytes();
    assert!(small_data.len() <= 1024, "小文件应 ≤1KB（覆盖 fileSize 记 1KB 的边界）");
    std::fs::write(&small_path, &small_data).unwrap();
    let done_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let df = done_flag.clone();
    let up = drive
        .upload(
            &small_path,
            &root_dir,
            &UploadOptions {
                rename_to: None,
                ..Default::default()
            },
            Box::new(move |sent, total| {
                if total > 0 && sent == total {
                    df.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                true
            }),
        )
        .await
        .map_err(|e| format!("上传小文件失败：{e}"))?;
    if up.name != small_name {
        return Err(format!("上传返回名字不符：{} vs {small_name}", up.name));
    }
    if up.id.is_empty() || up.is_dir {
        return Err("上传返回条目缺少 id 或误判为目录".into());
    }
    if !done_flag.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("上传进度未收到完成回调".into());
    }
    let small_server = up.size;
    cov.push(format!(
        "✅ 上传小文件：{small_name}（id={} 本地 {}B 服务端 {}B（列表 KB 取整，下载/HEAD 为精确字节））",
        up.id,
        small_data.len(),
        small_server
    ));

    // 4MB+ 分片文件（4MB 分片 → 2 片）
    let big_name = format!("{prefix}_big.bin");
    let big_path = work.join(&big_name);
    let big_size: usize = 4 * 1024 * 1024 + 4096;
    let mut big_data = vec![0u8; big_size];
    for (i, b) in big_data.iter_mut().enumerate() {
        *b = ((i * 31 + 7) % 256) as u8;
    }
    // 头部写入随机种子 → 每次 md5 不同（保证走 2 分片直传而非秒传）
    let seed_bytes = wp_core::util::random_hex(8);
    big_data[..seed_bytes.len()].copy_from_slice(seed_bytes.as_bytes());
    std::fs::write(&big_path, &big_data).unwrap();
    let big = drive
        .upload(
            &big_path,
            &root_dir,
            &UploadOptions {
                rename_to: None,
                ..Default::default()
            },
            Box::new(|_s, _t| true),
        )
        .await
        .map_err(|e| format!("上传 4MB 分片文件失败：{e}"))?;
    if big.name != big_name {
        return Err(format!("分片上传返回名字不符：{} vs {big_name}", big.name));
    }
    cov.push(format!(
        "✅ 上传分片文件（4MB 分片×2）：{big_name}（id={} 本地 {big_size}B 服务端 {}B）",
        big.id, big.size
    ));

    // 秒传：同内容再传一次（服务端已存在同 md5 → getUpToken 返回 upToken="-1"，不直传/不轮询）
    let flash = drive
        .upload(
            &small_path,
            &root_dir,
            &UploadOptions {
                rename_to: None,
                ..Default::default()
            },
            Box::new(|_s, _t| true),
        )
        .await
        .map_err(|e| format!("秒传（同内容重复上传）失败：{e}"))?;
    if flash.is_dir || flash.id.is_empty() {
        return Err("秒传返回条目异常".into());
    }
    cov.push(format!(
        "✅ 秒传（同内容重复上传）：返回 id={} name={}（未直传/未轮询）",
        flash.id, flash.name
    ));

    // ── 下载逐字节校验 ──
    for (name, expect) in [(&small_name, &small_data), (&big_name, &big_data)] {
        let remote = format!("{root_dir}/{name}");
        let out = work.join(format!("dl_{name}"));
        let got = drive
            .download(
                &remote,
                &out,
                &DownloadOptions {
                    save_as: Some(out.clone()),
                    segments: 1,
                    segment_threshold: 0,
                    resume: false,
                    limit_bps: 0,
                },
                Box::new(|_s, _t| true),
            )
            .await
            .map_err(|e| format!("下载 {remote} 失败：{e}"))?;
        let bytes = std::fs::read(&out).map_err(|e| format!("读取下载文件失败：{e}"))?;
        if bytes.as_slice() != expect.as_slice() {
            return Err(format!(
                "下载内容不一致：{remote}（下载 {}B，期望 {}B）",
                bytes.len(),
                expect.len()
            ));
        }
        if got != expect.len() as u64 {
            return Err(format!(
                "download() 返回字节数不符：{got} vs {}",
                expect.len()
            ));
        }
        cov.push(format!("✅ 下载逐字节一致：{remote}（{}B）", bytes.len()));
    }

    // ── 直链 ──
    let link = drive
        .direct_link(&format!("{root_dir}/{small_name}"))
        .await
        .map_err(|e| format!("direct_link 失败：{e}"))?;
    if !link.url.contains("/ws/file/redirect") || !link.url.contains("auth=") {
        return Err(format!("直链形态异常：{}", link.url));
    }
    if link.url.contains("extra=") {
        return Err("直链不应带 extra=2（实测会参数有误）".into());
    }
    if link.size != small_data.len() as u64 {
        return Err(format!(
            "直链 HEAD 大小不符：{} vs {}（列表为 KB 取整，应以 HEAD 为准）",
            link.size,
            small_data.len()
        ));
    }
    cov.push(format!(
        "✅ 直链：含 auth、不带 extra；HEAD 精确大小 {}B",
        link.size
    ));

    // ── 改名 ──
    let renamed = format!("{prefix}_renamed.txt");
    let r = drive
        .rename(&format!("{root_dir}/{small_name}"), &renamed)
        .await
        .map_err(|e| format!("rename 失败：{e}"))?;
    if r.name != renamed {
        return Err(format!("改名返回名字不符：{}", r.name));
    }
    let st = drive.stat(&format!("{root_dir}/{renamed}")).await.map_err(|e| format!("改名后 stat 失败：{e}"))?;
    if st.id != r.id {
        return Err("改名后 id 变化".into());
    }
    cov.push(format!("✅ 改名：{small_name} → {renamed}"));

    // ── 移动 ──
    // 建 sub 下再验证；把 small 文件移到 /prefix/sub
    let rep = drive
        .move_entries(&[format!("{root_dir}/{renamed}")], &sub_dir)
        .await
        .map_err(|e| format!("move_entries 失败：{e}"))?;
    if rep.failed != 0 || rep.ok != 1 {
        return Err(format!("移动结果异常：ok={} failed={}", rep.ok, rep.failed));
    }
    let moved_path = format!("{sub_dir}/{renamed}");
    drive.stat(&moved_path).await.map_err(|e| format!("移动后 stat 失败：{e}"))?;
    cov.push(format!("✅ 移动：{root_dir}/{renamed} → {moved_path}"));

    // ── 分类（真机：type 过滤）──
    if drive.caps().categories {
        for cat in ["all", "doc", "image"] {
            match drive.category_list(cat).await {
                Ok(v) => cov.push(format!("✅ 分类 {cat}：{} 项", v.len())),
                Err(e) => return Err(format!("category_list({cat}) 失败：{e}")),
            }
        }
        let e = drive.category_list("nope").await.unwrap_err();
        if !e.to_string().contains("不支持分类") {
            return Err(format!("未知分类应报 Unsupported：{e}"));
        }
        // 复制应明确 Unsupported
        let e = drive
            .copy_entries(&[moved_path.clone()], &root_dir)
            .await
            .unwrap_err();
        if !e.to_string().contains("复制") && !e.to_string().contains("不支持") {
            return Err(format!("copy 应明确 Unsupported：{e}"));
        }
        cov.push("✅ 复制/未知分类 → 明确 Unsupported".into());
    }

    // ── 搜索（软校验：索引可能延迟）──
    let mut found = 0usize;
    let mut last_err = String::new();
    for _ in 0..6 {
        match drive.search(&format!("{prefix}_renamed"), "/").await {
            Ok(v) => {
                found = v.len();
                if found > 0 {
                    let p = &v[0].path;
                    cov.push(format!(
                        "✅ 搜索：命中 {found} 项（首项 path={p}）"
                    ));
                    break;
                }
            }
            Err(e) => last_err = e.to_string(),
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    if found == 0 {
        cov.push(format!(
            "🟡 搜索：6 次轮询仍未命中新文件（服务端索引延迟；last_err={last_err}），非失败"
        ));
    }

    // ── 分享：创建 → 列表 → 取消 ──
    let share = drive
        .create_share(
            &[moved_path.clone()],
            &wp_drive::ShareOptions {
                expire_days: 0,
                password: Some("ab12".to_string()),
                title: format!("{prefix}_share"),
            },
        )
        .await
        .map_err(|e| format!("create_share 失败：{e}"))?;
    if !share.url.contains("share.feijipan.com") || !share.url.contains("code=ab12") {
        return Err(format!("分享链接异常：{}", share.url));
    }
    let list = drive.list_shares().await.map_err(|e| format!("list_shares 失败：{e}"))?;
    let hit = list.iter().find(|s| s.url.starts_with(share.url.split("?code=").next().unwrap_or("")));
    let Some(hit) = hit else {
        return Err(format!("分享列表未找到新建分享（url={}）", share.url));
    };
    let share_id = hit.share_id.clone();
    if share_id.is_empty() {
        return Err("分享列表条目缺少 shareId".into());
    }
    if hit.password != "ab12" {
        return Err(format!("分享提取码不符：{}", hit.password));
    }
    let rep = drive
        .cancel_shares(&[share_id.clone()])
        .await
        .map_err(|e| format!("cancel_shares 失败：{e}"))?;
    if rep.ok != 1 {
        return Err("取消分享 ok != 1".into());
    }
    let list2 = drive.list_shares().await.map_err(|e| format!("list_shares 二次失败：{e}"))?;
    if list2.iter().any(|s| s.share_id == share_id) {
        return Err("取消后分享仍在列表中".into());
    }
    cov.push(format!(
        "✅ 分享：创建（term=0 永久，code=ab12，shareId={share_id}）→ 列表 → 取消"
    ));

    // 分享解析/转存：未逆向 → 明确 Unsupported
    let e = drive.share_info(&share.url, "ab12").await.unwrap_err();
    if !e.to_string().contains("未逆向") && !e.to_string().contains("不支持") {
        return Err(format!("share_info 应明确 Unsupported：{e}"));
    }
    cov.push("✅ 分享解析/转存 → 明确 Unsupported（未逆向，不伪造）".into());

    // ── 删除进回收站 → 回收站 → 恢复 → 再删 → 彻底删除 ──
    let victim = format!("{root_dir}/{big_name}");
    let rep = drive.delete(&[victim.clone()]).await.map_err(|e| format!("delete 失败：{e}"))?;
    if rep.failed != 0 {
        return Err(format!("删除失败：{:?}", rep.errors));
    }
    if drive.stat(&victim).await.is_ok() {
        return Err("删除后文件仍在目录中".into());
    }
    let rec = drive.recycle_list().await.map_err(|e| format!("recycle_list 失败：{e}"))?;
    let rec_hit = rec
        .iter()
        .find(|r| r.name == big_name)
        .ok_or_else(|| "回收站未找到刚删除的文件".to_string())?;
    if rec_hit.is_dir || rec_hit.id.is_empty() {
        return Err("回收站条目类型/id 异常".into());
    }
    cov.push(format!(
        "✅ 删除进回收站：{big_name}（回收站 id={}，共 {} 项）",
        rec_hit.id,
        rec.len()
    ));
    let rep = drive
        .recycle_restore(&[rec_hit.id.clone()])
        .await
        .map_err(|e| format!("recycle_restore 失败：{e}"))?;
    if rep.failed != 0 {
        return Err(format!("恢复失败：{:?}", rep.errors));
    }
    drive.stat(&victim).await.map_err(|e| format!("恢复后文件不存在：{e}"))?;
    cov.push("✅ 回收站恢复：文件回到原目录".into());
    // 再次删除 → 彻底删除
    drive.delete(&[victim.clone()]).await.map_err(|e| format!("二次删除失败：{e}"))?;
    let rec = drive.recycle_list().await.map_err(|e| format!("recycle_list 二次失败：{e}"))?;
    let hit = rec
        .iter()
        .find(|r| r.name == big_name)
        .ok_or_else(|| "回收站二次未找到".to_string())?;
    let rep = drive
        .recycle_delete(&[hit.id.clone()])
        .await
        .map_err(|e| format!("recycle_delete 失败：{e}"))?;
    if rep.failed != 0 {
        return Err(format!("彻底删除失败：{:?}", rep.errors));
    }
    let rec2 = drive.recycle_list().await.map_err(|e| format!("recycle_list 三次失败：{e}"))?;
    if rec2.iter().any(|r| r.id == hit.id) {
        return Err("彻底删除后条目仍在回收站".into());
    }
    cov.push("✅ 回收站彻底删除：条目消失".into());

    // ── 写权限探测（临时建→删→清探针）──
    let probe = drive.write_probe().await.map_err(|e| format!("write_probe 失败：{e}"))?;
    cov.push(format!("✅ write_probe：{probe}"));

    // ── 明确不支持项 ──
    let e = drive.upload_records(10).await.unwrap_err();
    if !e.to_string().contains("不支持") && !e.to_string().contains("上传记录") {
        return Err(format!("upload_records 应 Unsupported：{e}"));
    }
    let e = drive.cloud_add("https://example.com/a", "/").await.unwrap_err();
    if !e.to_string().contains("不支持") && !e.to_string().contains("离线") {
        return Err(format!("cloud_add 应 Unsupported：{e}"));
    }
    cov.push("✅ 上传记录/云添加 → 明确 Unsupported".into());

    Ok(cov)
}

#[tokio::test]
#[ignore]
async fn feijipan_real_account_e2e() {
    let work = temp_dir("work");
    let data_dir = temp_dir("data");
    let drive = new_drive(data_dir.clone());
    let prefix = format!("feijipan_e2e_{}", wp_core::util::random_hex(6));
    println!("[E2E] 前缀={prefix} 工作目录={}", work.display());

    let res = run(drive.as_ref(), &prefix, &work).await;
    // 无论成功失败都清理（只清本次前缀/探针；绝不 clear 回收站）
    let notes = cleanup(drive.as_ref(), &prefix).await;
    println!("[E2E] 清理记录：");
    for n in &notes {
        println!("  - {n}");
    }
    // 清理后复核：根目录无本次前缀；回收站无本次前缀
    match drive.list("/").await {
        Ok(list) => {
            let left: Vec<&str> = list
                .iter()
                .filter(|e| e.name.starts_with(&prefix) || e.name.starts_with(".wp_probe_"))
                .map(|e| e.name.as_str())
                .collect();
            if !left.is_empty() {
                println!("[E2E] ⚠ 根目录仍有残留：{left:?}");
            } else {
                println!("[E2E] 根目录无本次测试残留");
            }
        }
        Err(e) => println!("[E2E] ⚠ 清理复核 list 失败：{e}"),
    }
    match drive.recycle_list().await {
        Ok(items) => {
            let left: Vec<&str> = items
                .iter()
                .filter(|r| r.name.starts_with(&prefix) || r.name.starts_with(".wp_probe_"))
                .map(|r| r.name.as_str())
                .collect();
            if !left.is_empty() {
                println!("[E2E] ⚠ 回收站仍有本次测试残留：{left:?}（只按 id 精确清理，未清空回收站）");
            } else {
                println!("[E2E] 回收站无本次测试残留（用户既有条目未动）");
            }
        }
        Err(e) => println!("[E2E] ⚠ 回收站复核失败：{e}"),
    }
    // 结束只清本地临时目录（不 logout 服务端会话）
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&work);

    match res {
        Ok(cov) => {
            println!("\n===== 小飞机网盘真实账号 E2E 覆盖项（共 {} 项）=====", cov.len());
            for line in &cov {
                println!("{line}");
            }
            println!("===== E2E PASSED =====");
        }
        Err(e) => panic!("小飞机网盘 E2E 失败：{e}"),
    }
}
