//! 迅雷云盘真机联调工具（手动运行，不参与 cargo test）。
//!
//! 用法：
//! ```text
//! cargo run -p wp-drive-xunlei --example xunlei_live -- <登录态JSON> <工作目录> [small|large]
//! ```
//! 会在账号根目录创建随机测试目录并清理；请使用测试账号/小文件。

use std::path::PathBuf;
use wp_core::model::{DownloadOptions, ProgressFn, UploadOptions};
use wp_drive::{Drive, DriveInit};

fn progress(label: &'static str) -> ProgressFn {
    let mut last_print = 0u64;
    Box::new(move |done, total| {
        if done == 0 || done == total || done.saturating_sub(last_print) >= 4 * 1024 * 1024 {
            println!("  {label}: {done}/{total}");
            last_print = done;
        }
        true
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("用法: xunlei_live <登录态JSON> <工作目录> [small|large]");
        std::process::exit(2);
    }
    let token_path = PathBuf::from(&args[1]);
    let work_dir = PathBuf::from(&args[2]);
    let mode = args.get(3).map(String::as_str).unwrap_or("small");
    std::fs::create_dir_all(&work_dir)?;
    let token_text = std::fs::read_to_string(&token_path)?;
    let drive: std::sync::Arc<dyn Drive> = wp_drive_xunlei::create(DriveInit {
        id: "xunlei-live".into(),
        name: "迅雷云盘".into(),
        data_dir: work_dir.join("账号"),
        threads: 0,
        verbose: true,
    })?;

    println!("== 登录 ==");
    let account = if mode == "resume" {
        println!("(resume 模式：不重新导入 token，直接使用已有凭证/触发刷新)");
        drive.account().await?
    } else {
        drive.login_token(&token_text, "").await?
    };
    println!(
        "account: display={} user={} quota={:?}",
        account.display_name, account.user_name, account.quota
    );

    println!("== 列根目录 ==");
    let root = drive.list("/").await?;
    println!("root entries: {}", root.len());
    for e in root.iter().take(5) {
        println!("  {} {} {}", if e.is_dir { "DIR " } else { "FILE" }, e.name, e.size);
    }
    if mode == "resume" {
        println!("resume OK");
        return Ok(());
    }

    let test_dir = format!("/wp_xunlei_live_{}", wp_core::util::random_hex(8));
    println!("== 建测试目录 {test_dir} ==");
    let dir = drive.ensure_dir(&test_dir).await?;
    println!("created: {} id={}", dir.path, dir.id);

    let local_dir = work_dir.join("本地测试");
    std::fs::create_dir_all(&local_dir)?;
    let (file_name, bytes) = if mode == "large" {
        let size = 12 * 1024 * 1024usize;
        let data: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
        ("wp_live_large.bin".to_string(), data)
    } else {
        let data: Vec<u8> = (0..300 * 1024usize).map(|i| (i * 7 % 253) as u8).collect();
        ("wp_live_small.bin".to_string(), data)
    };
    let local = local_dir.join(&file_name);
    std::fs::write(&local, &bytes)?;
    let remote_path = format!("{test_dir}/{file_name}");

    println!("== 上传 {} ({} bytes) ==", file_name, bytes.len());
    let uploaded = drive
        .upload(
            &local,
            &test_dir,
            &UploadOptions::default(),
            progress("upload"),
        )
        .await?;
    println!("uploaded: {} id={} size={}", uploaded.path, uploaded.id, uploaded.size);

    println!("== 列表确认 ==");
    let entries = drive.list(&test_dir).await?;
    for e in &entries {
        println!("  {} {} id={} size={}", if e.is_dir { "DIR" } else { "FILE" }, e.name, e.id, e.size);
    }
    if !entries.iter().any(|e| e.name == file_name) {
        return Err("上传后列表未找到文件".into());
    }

    println!("== 直链 ==");
    let link = drive.direct_link(&remote_path).await?;
    println!(
        "link: name={} size={} ua={:?} url_len={}",
        link.file_name,
        link.size,
        link.headers.first().map(|(_, v)| v.as_str()),
        link.url.len()
    );

    println!("== 下载 ==");
    let dl_path = local_dir.join("下载.result");
    let n = drive
        .download(
            &remote_path,
            &dl_path,
            &DownloadOptions::default(),
            progress("download"),
        )
        .await?;
    let got = std::fs::read(&dl_path)?;
    println!("downloaded: {n} bytes, equal={}", got == bytes);

    println!("== 重命名 ==");
    let new_name = "wp_live_renamed.bin";
    let renamed = drive.rename(&remote_path, new_name).await?;
    println!("renamed: {} id={}", renamed.path, renamed.id);
    let renamed_path = format!("{test_dir}/{new_name}");

    println!("== 复制 ==");
    let copy_dir = format!("{test_dir}/复制目标");
    drive.ensure_dir(&copy_dir).await?;
    let copy_report = drive
        .copy_entries(&[renamed_path.clone()], &copy_dir)
        .await?;
    println!("copy: {}", copy_report.summary());
    for e in &copy_report.errors {
        println!("  copy error: {e}");
    }

    println!("== 建子目录 + 移动 ==");
    let sub = format!("{test_dir}/子目录");
    drive.ensure_dir(&sub).await?;
    let move_report = drive.move_entries(&[renamed_path.clone()], &sub).await?;
    println!("move: {}", move_report.summary());
    for e in &move_report.errors {
        println!("  move error: {e}");
    }

    println!("== 删除测试目录 ==");
    let del = drive.delete(&[test_dir.clone()]).await?;
    println!("delete: {}", del.summary());
    let final_root = drive.list("/").await?;
    println!("cleanup check: dir still listed = {}", final_root.iter().any(|e| e.name == test_dir.trim_start_matches('/')));
    println!("OK");
    Ok(())
}
