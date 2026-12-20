//! aria2 外部下载器集成（可选加速）。
//!
//! 背景：网盘非会员经常按连接/账号限速。内置下载器已经支持多段 Range，但部分网盘对
//! 单 IP/单账号的并发连接仍有限制；这里在下载任务上接入 aria2c（多连接 + 分片 +
//! 断点续传），可自动探测/下载 aria2c，并在任何失败时回退到内置下载器（零风险）。
//!
//! - 仅用于普通 HTTP 直链（HLS/m3u8 仍走内置下载器）；
//! - 自动下载：Windows 从 aria2 官方 GitHub Release 取 `aria2-1.37.0-win-64bit-build1.zip`，
//!   解压到 `<数据目录>/工具/aria2/aria2c.exe`；Linux 使用系统 `aria2c`（PATH）或配置路径；
//! - 进度：轮询目标文件大小（aria2 直接写最终文件；文件增长即已下载部分），
//!   通过内置 `ProgressFn` 回报进度/取消；暂停/取消会杀掉 aria2c 子进程（保留 `*.aria2`
//!   控制文件，下次继续续传）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use wp_core::model::ProgressFn;
use wp_core::{Error, Result};
use wp_net::download::{download, DownloadRequest};
use tokio::io::{AsyncBufReadExt, BufReader};

/// aria2 官方 Windows 64 位发布包（固定版本 + 固定 URL；约 2.4 MB）。
const ARIA2_VERSION: &str = "1.37.0";
const ARIA2_WIN_ZIP_URL: &str = "https://github.com/aria2/aria2/releases/download/release-1.37.0/aria2-1.37.0-win-64bit-build1.zip";

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "aria2c.exe"
    } else {
        "aria2c"
    }
}

/// 候选路径：显式配置 → 环境变量 → `<工具目录>/aria2` → PATH。
pub fn locate_aria2(hint: &str, tool_dir: &Path) -> Option<PathBuf> {
    let hint = hint.trim();
    if !hint.is_empty() {
        let p = PathBuf::from(hint);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(p) = std::env::var("WP_ARIA2C") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    for cand in [
        tool_dir.join(exe_name()),
        tool_dir.join("aria2").join(exe_name()),
        tool_dir.join("aria2").join("aria2c.exe"),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    find_in_path(exe_name())
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
        if cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe") {
            let cand = dir.join(format!("{name}.exe"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn find_file(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let mut subdirs = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() && p.file_name().and_then(|s| s.to_str()) == Some(name) {
                return Some(p);
            }
            if p.is_dir() {
                subdirs.push(p);
            }
        }
    }
    for sub in subdirs {
        if let Some(found) = find_file(&sub, name, depth - 1) {
            return Some(found);
        }
    }
    None
}

/// 确保有可用的 aria2c：已存在直接返回；否则 Windows 自动下载官方包并解压。
///
/// 任何一步失败都返回可读错误（调用方回退内置下载器），不会让下载任务失败。
pub async fn ensure_aria2(tool_dir: &Path, hint: &str) -> Result<PathBuf> {
    if let Some(p) = locate_aria2(hint, tool_dir) {
        return Ok(p);
    }
    if !cfg!(windows) {
        return Err(Error::other(
            "未找到 aria2c（Linux 可用系统包管理器安装 aria2，或设置 WP_ARIA2C / 设置页 aria2c 路径）",
        ));
    }
    static ENSURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = ENSURE_LOCK.lock().await;
    // 等锁期间可能已被另一个下载任务装好
    if let Some(p) = locate_aria2(hint, tool_dir) {
        return Ok(p);
    }
    tokio::fs::create_dir_all(tool_dir)
        .await
        .map_err(|e| Error::other(format!("创建 aria2 工具目录失败：{e}")))?;
    let zip_path = tool_dir.join("aria2-release.zip");
    wp_core::log_info!(
        "传输",
        "未找到 aria2c，自动下载官方 aria2 v{ARIA2_VERSION}（仅用于多连接下载加速）…"
    );
    let client = wp_net::build_client_default();
    let req = DownloadRequest {
        url: ARIA2_WIN_ZIP_URL.to_string(),
        headers: vec![("user-agent".into(), "wp-transfer-aria2".into())],
        dest: zip_path.clone(),
        expected_size: 0,
        segments: 1,
        segment_threshold: u64::MAX,
        resume: true,
        limit_bps: 0,
        max_range_span: 0,
    };
    let progress: ProgressFn = Box::new(|_, _| true);
    download(&client, req, progress)
        .await
        .map_err(|e| Error::other(format!("下载 aria2 安装包失败：{e}")))?;
    let unpack = tool_dir.join("unpack");
    let _ = tokio::fs::remove_dir_all(&unpack).await;
    tokio::fs::create_dir_all(&unpack)
        .await
        .map_err(|e| Error::other(format!("创建 aria2 解压目录失败：{e}")))?;
    let zip_str = zip_path.to_string_lossy().to_string();
    let unpack_str = unpack.to_string_lossy().to_string();
    let status = tokio::task::spawn_blocking(move || {
        // Windows 10+ 自带 bsdtar（system32\tar.exe）可解 zip；失败再退回 PowerShell。
        let tar_ok = std::process::Command::new("tar")
            .args(["-xf", &zip_str, "-C", &unpack_str])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if tar_ok {
            return true;
        }
        let script = format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            zip_str.replace('\'', "''"),
            unpack_str.replace('\'', "''")
        );
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    if !status {
        return Err(Error::other("解压 aria2 安装包失败（tar/PowerShell 均失败）"));
    }
    let found = find_file(&unpack, "aria2c.exe", 4)
        .ok_or_else(|| Error::other("aria2 安装包内未找到 aria2c.exe"))?;
    let exe = tool_dir.join(exe_name());
    if found != exe {
        tokio::fs::copy(&found, &exe)
            .await
            .map_err(|e| Error::other(format!("安装 aria2c.exe 失败：{e}")))?;
    }
    let _ = tokio::fs::remove_file(&zip_path).await;
    let _ = tokio::fs::remove_dir_all(&unpack).await;
    wp_core::log_info!("传输", "aria2c 已安装：{}", exe.display());
    Ok(exe)
}

fn header_line(k: &str, v: &str) -> String {
    let clean = |s: &str| s.replace('\r', " ").replace('\n', " ");
    format!("{}: {}", clean(k), clean(v))
}

/// 用 aria2c 下载一个普通 HTTP 直链到 `dest`（**最终文件路径**，aria2 直接写入）。
///
/// `expected` > 0 时校验最终大小；`progress(done,total)` 返回 false → 杀掉子进程并返回
/// `Error::Canceled`（保留 `.aria2` 断点文件）。成功返回最终大小。
#[allow(clippy::too_many_arguments)]
pub async fn run_aria2_download(
    aria2c: &Path,
    url: &str,
    headers: &[(String, String)],
    dest: &Path,
    expected: u64,
    connections: usize,
    limit_bps: u64,
    mut progress: ProgressFn,
) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| Error::other(format!("创建下载目录失败：{e}")))?;
    }
    if expected > 0 {
        if let Ok(m) = std::fs::metadata(dest) {
            if m.len() == expected {
                let _ = progress(expected, expected);
                return Ok(expected);
            }
        }
    }
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = dest
        .file_name()
        .ok_or_else(|| Error::other("下载目标文件名无效"))?
        .to_string_lossy()
        .to_string();
    let conns = connections.clamp(1, 16);
    let mut cmd = tokio::process::Command::new(aria2c);
    cmd.arg(format!("--dir={}", dir.display()));
    cmd.arg(format!("--out={name}"));
    cmd.arg("--continue=true");
    cmd.arg("--auto-file-renaming=false");
    cmd.arg("--allow-overwrite=true");
    cmd.arg("--file-allocation=none");
    cmd.arg("--console-log-level=warn");
    cmd.arg("--summary-interval=0");
    cmd.arg("--download-result=hide");
    cmd.arg("--enable-color=false");
    if conns > 1 {
        cmd.arg(format!("--split={conns}"));
        cmd.arg(format!("--max-connection-per-server={conns}"));
        cmd.arg("--min-split-size=1M");
        // 按顺序取 piece，使已下载部分尽量是连续前缀（边下边播可播放已有开头）。
        cmd.arg("--stream-piece-selector=inorder");
        cmd.arg("--piece-length=1M");
    }
    if limit_bps > 0 {
        cmd.arg(format!("--max-overall-download-limit={limit_bps}"));
    }
    for proxy_env in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(proxy) = std::env::var(proxy_env) {
            if !proxy.trim().is_empty() {
                cmd.arg(format!("--all-proxy={}", proxy.trim()));
                break;
            }
        }
    }
    for (k, v) in headers {
        if k.trim().is_empty() || v.trim().is_empty() {
            continue;
        }
        cmd.arg(format!("--header={}", header_line(k, v)));
    }
    cmd.arg(url);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        // 不弹出黑框控制台（GUI 进程子进程）
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::other(format!("启动 aria2c 失败（{}）：{e}", aria2c.display())))?;
    let started = std::time::Instant::now();
    loop {
        let exited = child
            .try_wait()
            .map_err(|e| Error::other(format!("等待 aria2c 失败：{e}")))?;
        let done = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        let total = expected.max(done);
        if !progress(done, total) {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(Error::Canceled("用户暂停/取消 aria2c 下载".into()));
        }
        if let Some(status) = exited {
            if !status.success() {
                return Err(Error::other(format!(
                    "aria2c 下载失败（退出码 {:?}，文件 {} B / 预期 {} B）",
                    status.code(),
                    done,
                    expected
                )));
            }
            let done = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
            if expected > 0 && done < expected {
                return Err(Error::other(format!(
                    "aria2c 提前结束：{} B / 预期 {} B",
                    done, expected
                )));
            }
            let _ = progress(done, total.max(done));
            wp_core::log_info!(
                "传输",
                "aria2c 下载完成：{}（{} B，耗时 {:.1}s）",
                dest.display(),
                done,
                started.elapsed().as_secs_f64()
            );
            return Ok(done);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// aria2 BT 任务进度（解析 `--summary-interval=1` 的输出）。
#[derive(Debug, Clone, Default)]
pub struct Aria2BtProgress {
    pub done: u64,
    pub total: u64,
    pub rate: f64,
    pub peers: u32,
    pub seeds: u32,
    pub progress: f64,
}

/// aria2 BT 下载参数（`.torrent` / magnet）。
#[derive(Debug, Clone)]
pub struct Aria2BtOptions {
    pub save_dir: PathBuf,
    pub trackers: Vec<String>,
    pub max_peers: usize,
    pub listen_port: u16,
    pub seed_time_min: u32,
    pub limit_bps: u64,
}

fn parse_size_token(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult = match unit {
        "B" | "b" => 1.0,
        "KiB" | "kB" | "KB" => 1024.0,
        "MiB" | "MB" => 1024.0 * 1024.0,
        "GiB" | "GB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" | "TB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((n * mult) as u64)
}

/// 解析 aria2c 的 BitTorrent summary 行，例如：
/// `[#c66a44 86MiB/758MiB(11%) CN:17 SD:12 DL:8.7MiB ETA:1m16s]`。
pub fn parse_aria2_bt_summary(line: &str) -> Option<Aria2BtProgress> {
    let l = line.trim();
    if !l.starts_with("[#") || !l.contains('%') { return None; }
    let tokens: Vec<&str> = l.split_whitespace().collect();
    let mut p = Aria2BtProgress::default();
    let mut got = false;
    for t in &tokens {
        if let Some(rest) = t.strip_prefix("CN:") {
            p.peers = rest.trim_end_matches(']').parse().unwrap_or(0);
            got = true;
        } else if let Some(rest) = t.strip_prefix("SD:") {
            p.seeds = rest.trim_end_matches(']').parse().unwrap_or(0);
            got = true;
        } else if let Some(rest) = t.strip_prefix("DL:") {
            p.rate = parse_size_token(rest.trim_end_matches(']')).map(|b| b as f64).unwrap_or(0.0);
            got = true;
        } else if t.contains('/') && t.contains('(') && t.contains('%') {
            let clean = t.trim_end_matches(']').split('(').next().unwrap_or(t);
            let mut parts = clean.split('/');
            if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                if let (Some(done), Some(total)) = (parse_size_token(a), parse_size_token(b)) {
                    p.done = done; p.total = total; got = true;
                    if total > 0 {
                        p.progress = (done as f64 / total as f64).clamp(0.0, 1.0);
                    }
                }
            }
            if let Some(pct) = t.split('(').nth(1).and_then(|x| x.split('%').next()) {
                if let Ok(v) = pct.parse::<f64>() { p.progress = (v / 100.0).clamp(0.0, 1.0); got = true; }
            }
        }
    }
    got.then_some(p)
}

/// 用 aria2c 下载 BitTorrent 任务（`.torrent` 文件路径或 `magnet:` URI）。
///
/// 与 qBittorrent 的差异见 docs；这里直接走 aria2 的 `--bt-*` 能力：
/// DHT、LPD、PEX、XIU2 trackers、最大 peers、监听端口、上传/下载限速、做种时间。
/// `on_progress` 每次收到新进度回调；`should_stop` 返回 true 时杀掉 aria2c 并返回 Canceled。
pub async fn run_aria2_bt(
    aria2c: &Path,
    source: &str,
    opts: &Aria2BtOptions,
    mut on_progress: impl FnMut(Aria2BtProgress) + Send,
    should_stop: impl Fn() -> bool,
) -> Result<Aria2BtProgress> {
    tokio::fs::create_dir_all(&opts.save_dir)
        .await
        .map_err(|e| Error::other(format!("创建 BT 保存目录失败：{e}")))?;
    let mut cmd = tokio::process::Command::new(aria2c);
    cmd.arg(format!("--dir={}", opts.save_dir.display()));
    cmd.arg("--continue=true");
    cmd.arg("--auto-file-renaming=true");
    cmd.arg("--allow-overwrite=false");
    cmd.arg("--file-allocation=none");
    // notice 才会周期输出 BitTorrent summary（CN/SD/DL），供 BtManager 解析进度
    cmd.arg("--console-log-level=notice");
    cmd.arg("--summary-interval=1");
    cmd.arg("--download-result=hide");
    cmd.arg("--enable-color=false");
    cmd.arg("--follow-torrent=mem");
    cmd.arg("--bt-save-metadata=true");
    cmd.arg("--enable-dht=true");
    cmd.arg("--bt-enable-lpd=true");
    cmd.arg("--enable-peer-exchange=true");
    if opts.max_peers > 0 {
        cmd.arg(format!("--bt-max-peers={}", opts.max_peers.clamp(16, 2000)));
    }
    cmd.arg(format!("--listen-port={}", opts.listen_port.clamp(1024, 65535)));
    cmd.arg(format!("--seed-time={}", opts.seed_time_min));
    cmd.arg("--bt-stop-timeout=0");
    if opts.limit_bps > 0 {
        cmd.arg(format!("--max-overall-download-limit={}", opts.limit_bps));
    }
    let trackers: Vec<&str> = opts.trackers.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if !trackers.is_empty() {
        cmd.arg(format!("--bt-tracker={}", trackers.join(",")));
    }
    cmd.arg(source);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::other(format!("启动 aria2c BT 失败（{}）：{e}", aria2c.display())))?;
    let stdout = child.stdout.take().ok_or_else(|| Error::other("无法读取 aria2c BT 输出"))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut last = Aria2BtProgress::default();
    let mut last_line = String::new();
    let started = std::time::Instant::now();
    loop {
        if should_stop() {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(Error::Canceled("用户取消/暂停 BT 下载".into()));
        }
        match tokio::time::timeout(Duration::from_millis(250), lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                last_line = line.clone();
                if let Some(p) = parse_aria2_bt_summary(&line) {
                    last = p;
                    on_progress(last.clone());
                }
            }
            Ok(Ok(None)) => {
                let status = child.wait().await.map_err(|e| Error::other(format!("等待 aria2c BT 失败：{e}")))?;
                if !status.success() {
                    return Err(Error::other(format!(
                        "aria2c BT 下载失败（退出码 {:?}）：{}",
                        status.code(),
                        last_line.chars().take(200).collect::<String>()
                    )));
                }
                return Ok(last);
            }
            Ok(Err(e)) => return Err(Error::other(format!("读取 aria2c BT 输出失败：{e}"))),
            Err(_) => {
                if let Ok(Some(status)) = child.try_wait() {
                    // stdout 可能在退出后还有末尾行；再短暂排空
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                    while tokio::time::Instant::now() < deadline {
                        match tokio::time::timeout(Duration::from_millis(100), lines.next_line()).await {
                            Ok(Ok(Some(line))) => {
                                last_line = line.clone();
                                if let Some(p) = parse_aria2_bt_summary(&line) { last = p; on_progress(last.clone()); }
                            }
                            _ => break,
                        }
                    }
                    if !status.success() {
                        return Err(Error::other(format!(
                            "aria2c BT 下载失败（退出码 {:?}）：{}",
                            status.code(),
                            last_line.chars().take(200).collect::<String>()
                        )));
                    }
                    let _ = started;
                    return Ok(last);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_line_strips_crlf() {
        assert_eq!(header_line("Cookie", "a=1\r\nX: 2"), "Cookie: a=1  X: 2");
    }

    #[test]
    fn locate_aria2_uses_explicit_hint_when_it_exists() {
        let dir = std::env::temp_dir().join(format!("wp-aria2-hint-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let exe = dir.join("aria2c.exe");
        let _ = std::fs::write(&exe, b"x");
        assert_eq!(locate_aria2(&exe.to_string_lossy(), &dir), Some(exe.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 真机校验：自动下载 aria2 官方 Windows 包并用 aria2c 实际下载一个公网小文件。
    /// 手动运行：cargo test -p wp-transfer aria2_live -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn aria2_live_ensure_and_download() {
        let dir = std::env::temp_dir().join("wp-aria2-live-test");
        let _ = std::fs::remove_dir_all(&dir);
        let exe = ensure_aria2(&dir, "").await.expect("ensure aria2");
        assert!(exe.is_file());
        let dest = dir.join("example.html");
        let progress: ProgressFn = Box::new(|_, _| true);
        let n = run_aria2_download(&exe, "https://example.com/", &[], &dest, 0, 4, 0, progress)
            .await
            .expect("aria2 download");
        assert!(n > 0 && dest.is_file(), "downloaded {n} bytes");
        let text = std::fs::read_to_string(&dest).unwrap_or_default();
        eprintln!("aria2 live ok: {n} bytes; sample: {}", &text[..text.len().min(60)]);
    }
}
