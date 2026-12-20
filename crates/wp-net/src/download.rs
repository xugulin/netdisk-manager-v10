//! 下载器：单连接断点续传 + 大文件多段并发，进度回调可取消。
//!
//! 约定：
//! * 半成品写到 `<目标>.part`（多段时为 `<目标>.part.N`），完成后原子改名为目标；
//! * 进度回调 `(已完成字节, 总字节)`，返回 `false` = 用户取消 → 返回
//!   [`wp_core::Error::Canceled`]，**保留** `<目标>.part` 供下次续传；
//! * 服务器不支持 Range 时自动退回整文件下载；
//! * 下载请求默认 `Accept-Encoding: identity`，避免 gzip 解压导致字节数错位；
//! * 支持限制**单次 Range 跨度**（`max_range_span`）：百度非会员大文件 CDN 会拒绝
//!   >约 5MB 跨度的 Range（403 `31326`）并拒绝无 Range 请求，此时必须拆成多个
//!   ≤跨度的有界 Range 请求（单连接循环 / 多段内循环都支持）。

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::io::SeekFrom;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use wp_core::model::ProgressFn;
use wp_core::{Error, Result};

/// 一次下载请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    /// 额外请求头（UA / Referer / Cookie 等，由适配器决定）
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// 本地目标路径
    pub dest: PathBuf,
    /// 预期大小（0 = 未知，从 Content-Length 推断）
    #[serde(default)]
    pub expected_size: u64,
    /// 多段数（1 = 单连接）
    #[serde(default = "default_segments")]
    pub segments: usize,
    /// 超过该大小才多段
    #[serde(default = "default_threshold")]
    pub segment_threshold: u64,
    /// 是否允许续传（读已有 .part）
    #[serde(default = "default_true")]
    pub resume: bool,
    /// 限速（字节/秒，0 = 不限）
    #[serde(default)]
    pub limit_bps: u64,
    /// 单次 HTTP Range 的最大跨度（字节；0 = 不限制，沿用原行为）。
    ///
    /// 用于 CDN 限制单次 Range 大小的场景（如百度非会员大文件 >约 5MB 返回 403）：
    /// 设置后单连接下载会按跨度循环请求，多段下载会在每段内再按跨度循环。
    #[serde(default)]
    pub max_range_span: u64,
}

fn default_segments() -> usize {
    4
}
fn default_threshold() -> u64 {
    32 * 1024 * 1024
}
fn default_true() -> bool {
    true
}

impl DownloadRequest {
    pub fn new(url: impl Into<String>, dest: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            headers: Vec::new(),
            dest: dest.into(),
            expected_size: 0,
            segments: 1,
            segment_threshold: default_threshold(),
            resume: true,
            limit_bps: 0,
            max_range_span: 0,
        }
    }

    pub fn header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((key.into(), value.into()));
        self
    }

    pub fn headers(mut self, hs: &[(String, String)]) -> Self {
        self.headers.extend(hs.iter().cloned());
        self
    }

    pub fn expected_size(mut self, size: u64) -> Self {
        self.expected_size = size;
        self
    }

    pub fn segments(mut self, n: usize) -> Self {
        self.segments = n.max(1);
        self
    }

    pub fn resume(mut self, yes: bool) -> Self {
        self.resume = yes;
        self
    }

    pub fn limit_bps(mut self, bps: u64) -> Self {
        self.limit_bps = bps;
        self
    }

    /// 限制单次 Range 跨度（0 = 不限制）。见 [`DownloadRequest::max_range_span`]。
    pub fn max_range_span(mut self, span: u64) -> Self {
        self.max_range_span = span;
        self
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

fn seg_part_path(dest: &Path, i: usize) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(format!(".part.{i}"));
    PathBuf::from(s)
}

fn fsize(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn ensure_parent(p: &Path) {
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
}

/// 下载入口。
pub async fn download(
    client: &reqwest::Client,
    req: DownloadRequest,
    mut progress: ProgressFn,
) -> Result<u64> {
    ensure_parent(&req.dest);
    let part = part_path(&req.dest);

    // 已完成？
    if let (true, n) = (req.resume, fsize(&part)) {
        if req.expected_size > 0 && n == req.expected_size {
            tokio::fs::rename(&part, &req.dest).await.map_err(io_err)?;
            let _ = progress(n, n);
            return Ok(n);
        }
    }

    // 是否走多段：要求已知大小、够大、当前没有可续传的 `.part` 半成品。
    // task-30：多段失败**不再删除分片**；保留 `.part.N`，引擎重试时从已下载偏移续传，
    // 避免百度等慢链路下载几分钟后因单个响应解码错误/断流而整文件重下。
    let have_partial = req.resume && fsize(&part) > 0;
    let n_seg = segment_count(&req);
    let have_segments = req.resume
        && n_seg > 1
        && (0..n_seg).any(|i| fsize(&seg_part_path(&req.dest, i)) > 0);
    if req.segments > 1
        && req.expected_size > req.segment_threshold
        && !have_partial
        && req.expected_size > 0
        && (n_seg > 1 || have_segments)
    {
        match download_segmented(client, &req, &mut progress).await {
            Ok(n) => return Ok(n),
            Err(e) if e.is_canceled() => return Err(e),
            Err(e) => {
                let progressed = (0..n_seg).any(|i| fsize(&seg_part_path(&req.dest, i)) > 0);
                if progressed {
                    wp_core::log_warn!(
                        "下载",
                        "多段下载中断（{e}）：已保留分片供重试续传（无需重启整个文件）"
                    );
                    return Err(e);
                }
                wp_core::log_debug!("下载", "多段下载失败（{e}），退回单连接");
                for i in 0..n_seg.max(req.segments) {
                    let _ = std::fs::remove_file(seg_part_path(&req.dest, i));
                }
            }
        }
    }

    download_single(client, &req, &mut progress).await
}

/// 实际使用的分片数（与 `download_segmented` 内部一致）。
fn segment_count(req: &DownloadRequest) -> usize {
    let total = req.expected_size;
    req.segments
        .clamp(2, 16)
        .min((total / (256 * 1024)).max(2) as usize)
}

fn io_err(e: std::io::Error) -> Error {
    Error::Io(e)
}

/// 取 URL 的 host（诊断日志用；失败返回空串）。
fn host_of(url: &str) -> &str {
    url.split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("")
}

async fn download_single(
    client: &reqwest::Client,
    req: &DownloadRequest,
    progress: &mut ProgressFn,
) -> Result<u64> {
    let part = part_path(&req.dest);
    let mut existing = if req.resume { fsize(&part) } else { 0 };
    if existing > 0 && req.expected_size > 0 && existing > req.expected_size {
        let _ = std::fs::remove_file(&part);
        existing = 0;
    }
    if req.expected_size > 0 && existing == req.expected_size {
        tokio::fs::rename(&part, &req.dest).await.map_err(io_err)?;
        let _ = progress(existing, req.expected_size);
        return Ok(existing);
    }

    // 需要限制单次 Range 跨度（如百度非会员大文件 CDN 拒绝 >约 5MB 跨度）→ 分块循环
    if req.max_range_span > 0 && req.expected_size > 0 {
        return download_single_ranged(client, req, progress, existing, &part).await;
    }

    let mut rb = client
        .get(&req.url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    for (k, v) in &req.headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    if existing > 0 {
        rb = rb.header(reqwest::header::RANGE, format!("bytes={existing}-"));
    }
    let resp = rb.send().await.map_err(crate::client::net_err)?;
    let status = resp.status().as_u16();
    if status == 416 {
        // 已经下载完（或服务端认为范围越界）→ 校验大小
        if req.expected_size > 0 && existing == req.expected_size {
            tokio::fs::rename(&part, &req.dest).await.map_err(io_err)?;
            return Ok(existing);
        }
        let _ = std::fs::remove_file(&part);
        return Err(Error::network("断点续传范围越界，已清理半成品，请重试"));
    }
    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        wp_core::log_debug!(
            "下载",
            "单连接失败：HTTP {status} host={} range={} body={}",
            host_of(&req.url),
            if existing > 0 {
                format!("bytes={existing}-")
            } else {
                "（无 Range）".to_string()
            },
            body.chars().take(200).collect::<String>()
        );
        return Err(crate::client::http_status_error(status, &body));
    }
    let is_partial = status == 206;
    if !is_partial {
        existing = 0; // 服务器忽略了 Range，从头写
    }
    let content_len = resp.content_length().unwrap_or(0);
    let total = if req.expected_size > 0 {
        req.expected_size
    } else if is_partial {
        existing + content_len
    } else {
        content_len
    };

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(existing > 0)
        .truncate(existing == 0)
        .open(&part)
        .await
        .map_err(io_err)?;
    let mut done = existing;
    let started = Instant::now();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(crate::client::net_err)?;
        file.write_all(&chunk).await.map_err(io_err)?;
        done += chunk.len() as u64;
        let keep = progress(done, total);
        if !keep {
            let _ = file.flush().await;
            return Err(Error::Canceled("用户取消/暂停".into()));
        }
        throttle(done, started, req.limit_bps).await;
    }
    file.flush().await.map_err(io_err)?;
    drop(file);
    tokio::fs::rename(&part, &req.dest).await.map_err(io_err)?;
    let _ = progress(done, total.max(done));
    Ok(done)
}

/// 分块 Range 单连接下载：每次只发 ≤`max_range_span` 的**有界** Range，追加写入 `.part`。
///
/// 适用：CDN 同时拒绝「无 Range 请求」和「大跨度 Range」（百度非会员大文件实测：
/// 无 Range/`bytes=0-`/跨度 >约 5MB 均 403 `31326`；≤5MB 有界 Range 才 206）。
async fn download_single_ranged(
    client: &reqwest::Client,
    req: &DownloadRequest,
    progress: &mut ProgressFn,
    mut existing: u64,
    part: &Path,
) -> Result<u64> {
    let total = req.expected_size;
    let span = req.max_range_span.max(64 * 1024);
    if existing > total {
        let _ = std::fs::remove_file(part);
        existing = 0;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(existing > 0)
        .truncate(existing == 0)
        .open(part)
        .await
        .map_err(io_err)?;
    let mut done = existing;
    let started = Instant::now();
    if done > 0 {
        let _ = progress(done, total);
    }
    while done < total {
        let start = done;
        let end = (start + span - 1).min(total - 1);
        let mut rb = client
            .get(&req.url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
        for (k, v) in &req.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let resp = rb.send().await.map_err(crate::client::net_err)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = resp.text().await.unwrap_or_default();
            wp_core::log_debug!(
                "下载",
                "分块失败：HTTP {status} host={} range=bytes={start}-{end} body={}",
                host_of(&req.url),
                body.chars().take(200).collect::<String>()
            );
            return Err(crate::client::http_status_error(status, &body));
        }
        if status == 200 {
            // 服务器忽略 Range：无法继续分块，清空重来并整文件写入
            let _ = file.flush().await;
            file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(part)
                .await
                .map_err(io_err)?;
            done = 0;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(crate::client::net_err)?;
                file.write_all(&chunk).await.map_err(Error::Io)?;
                done += chunk.len() as u64;
                if !progress(done, total.max(done)) {
                    let _ = file.flush().await;
                    return Err(Error::Canceled("用户取消/暂停".into()));
                }
                throttle(done, started, req.limit_bps).await;
            }
            break;
        }
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(crate::client::net_err)?;
            file.write_all(&chunk).await.map_err(Error::Io)?;
            done += chunk.len() as u64;
            if !progress(done, total.min(total.max(done))) {
                let _ = file.flush().await;
                return Err(Error::Canceled("用户取消/暂停".into()));
            }
            throttle(done, started, req.limit_bps).await;
        }
        if done <= start {
            return Err(Error::network(format!(
                "分块下载无进展：bytes={start}-{end}"
            )));
        }
    }
    file.flush().await.map_err(Error::Io)?;
    drop(file);
    let written = fsize(part);
    if written != total {
        let _ = std::fs::remove_file(part);
        return Err(Error::network(format!(
            "下载后大小不符：期望 {total}，实际 {written}"
        )));
    }
    tokio::fs::rename(part, &req.dest).await.map_err(io_err)?;
    let _ = progress(total, total);
    Ok(total)
}

async fn throttle(done: u64, started: Instant, limit_bps: u64) {
    if limit_bps == 0 {
        return;
    }
    let target = Duration::from_secs_f64(done as f64 / limit_bps as f64);
    let elapsed = started.elapsed();
    if target > elapsed {
        tokio::time::sleep(target - elapsed).await;
    }
}

/// 多段并发下载：每段独立 Range 写入分片文件，最后顺序合并。
async fn download_segmented(
    client: &reqwest::Client,
    req: &DownloadRequest,
    progress: &mut ProgressFn,
) -> Result<u64> {
    let total = req.expected_size;
    let n = segment_count(req);
    let seg_size = total / n as u64;
    let existing_total: u64 = (0..n)
        .map(|i| {
            let start = i as u64 * seg_size;
            let end = if i + 1 == n { total } else { (i as u64 + 1) * seg_size };
            fsize(&seg_part_path(&req.dest, i)).min(end - start)
        })
        .sum();
    let counter = Arc::new(AtomicU64::new(existing_total));
    let cancel = Arc::new(AtomicBool::new(false));
    let mut set = tokio::task::JoinSet::new();
    let resume = req.resume;

    for i in 0..n {
        let start = i as u64 * seg_size;
        let end = if i + 1 == n {
            total
        } else {
            (i as u64 + 1) * seg_size
        };
        let client = client.clone();
        let url = req.url.clone();
        let headers = req.headers.clone();
        let max_span = req.max_range_span;
        let dest = seg_part_path(&req.dest, i);
        let counter = counter.clone();
        let cancel = cancel.clone();
        set.spawn(async move {
            let seg_len = end - start;
            let existing = if resume { fsize(&dest).min(seg_len) } else { 0 };
            let mut pos = start + existing;
            let mut file = if existing == 0 {
                tokio::fs::File::create(&dest).await.map_err(Error::Io)?
            } else {
                let f = tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(&dest)
                    .await
                    .map_err(Error::Io)?;
                f.set_len(existing).await.map_err(Error::Io)?;
                f
            };
            if existing > 0 {
                file.seek(SeekFrom::Start(existing)).await.map_err(Error::Io)?;
            }
            // 每段内部按 max_span 再拆（0 = 整段一次请求，保持原行为）
            while pos < end {
                let req_end = if max_span > 0 {
                    (pos + max_span - 1).min(end - 1)
                } else {
                    end - 1
                };
                let mut rb = client
                    .get(&url)
                    .header(reqwest::header::ACCEPT_ENCODING, "identity")
                    .header(reqwest::header::RANGE, format!("bytes={pos}-{req_end}"));
                for (k, v) in &headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                let resp = rb.send().await.map_err(crate::client::net_err)?;
                let status = resp.status().as_u16();
                if !(200..300).contains(&status) {
                    let body = resp.text().await.unwrap_or_default();
                    wp_core::log_debug!(
                        "下载",
                        "分片 {i} 失败：HTTP {status} host={} range=bytes={pos}-{req_end} body={}",
                        host_of(&url),
                        body.chars().take(200).collect::<String>()
                    );
                    return Err(Error::network(format!("分片 {i} 下载失败：HTTP {status}")));
                }
                if status == 200 {
                    return Err(Error::network("服务器不支持分片 Range"));
                }
                let mut got = 0u64;
                let mut stream = resp.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Error::Canceled("用户取消/暂停".into()));
                    }
                    let chunk = chunk.map_err(crate::client::net_err)?;
                    file.write_all(&chunk).await.map_err(Error::Io)?;
                    got += chunk.len() as u64;
                    counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
                if got != req_end - pos + 1 {
                    return Err(Error::network(format!(
                        "分片 {i} 字节数不符：期望 {}，实际 {got}",
                        req_end - pos + 1
                    )));
                }
                pos = req_end + 1;
            }
            file.flush().await.map_err(Error::Io)?;
            Ok(())
        });
    }

    let mut last_report = 0u64;
    loop {
        tokio::select! {
            joined = set.join_next() => {
                match joined {
                    None => break,
                    Some(Err(e)) => {
                        cancel.store(true, Ordering::Relaxed);
                        set.abort_all();
                        return Err(Error::other(format!("分片任务崩溃：{e}")));
                    }
                    Some(Ok(Err(e))) => {
                        cancel.store(true, Ordering::Relaxed);
                        set.abort_all();
                        return Err(e);
                    }
                    Some(Ok(Ok(()))) => {}
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                let done = counter.load(Ordering::Relaxed).min(total);
                if done != last_report {
                    last_report = done;
                    if !progress(done, total) {
                        cancel.store(true, Ordering::Relaxed);
                        set.abort_all();
                        return Err(Error::Canceled("用户取消/暂停".into()));
                    }
                }
            }
        }
    }

    // 合并分片
    let dest = req.dest.clone();
    let part = part_path(&dest);
    tokio::task::spawn_blocking(move || -> Result<u64> {
        use std::io::Write;
        let mut out = std::fs::File::create(&part).map_err(Error::Io)?;
        let mut merged = 0u64;
        for i in 0..n {
            let seg = seg_part_path(&dest, i);
            let mut f = std::fs::File::open(&seg).map_err(Error::Io)?;
            merged += std::io::copy(&mut f, &mut out).map_err(Error::Io)?;
            let _ = std::fs::remove_file(&seg);
        }
        out.flush().map_err(Error::Io)?;
        drop(out);
        if merged != total {
            let _ = std::fs::remove_file(&part);
            return Err(Error::network(format!(
                "合并后大小不符：期望 {total}，实际 {merged}"
            )));
        }
        std::fs::rename(&part, &dest).map_err(Error::Io)?;
        Ok(merged)
    })
    .await
    .map_err(|e| Error::other(format!("合并分片任务失败：{e}")))??;

    let _ = progress(total, total);
    Ok(total)
}

#[cfg(test)]
mod tests {
    //! 用一个极简的本地 HTTP 服务验证：单连接 / 断点续传 / 多段合并 / 取消。
    use super::*;
    use std::io::Read as _;
    use std::io::Write;
    use std::net::TcpListener;

    fn body() -> Vec<u8> {
        (0..100_000u32).map(|i| (i % 251) as u8).collect()
    }

    /// 启动一次性测试服务：支持 Range，返回完整/部分内容。
    fn spawn_server(data: Vec<u8>, support_range: bool) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut start = 0usize;
                let mut end = data.len();
                let mut status = "200 OK";
                if support_range {
                    if let Some(line) = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    {
                        if let Some(v) = line.split('=').nth(1) {
                            let mut it = v.trim().split('-');
                            start = it.next().unwrap_or("0").trim().parse().unwrap_or(0);
                            end = it
                                .next()
                                .filter(|s| !s.trim().is_empty())
                                .and_then(|s| s.trim().parse().ok())
                                .unwrap_or(data.len() - 1)
                                + 1;
                            status = "206 Partial Content";
                        }
                    }
                } else {
                    start = 0;
                    end = data.len();
                }
                let piece = &data[start.min(data.len())..end.min(data.len())];
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    piece.len(),
                    start,
                    end.saturating_sub(1),
                    data.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(piece);
                let _ = s.flush();
            }
        });
        port
    }

    fn tmpfile(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wpnet-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[tokio::test]
    async fn single_download() {
        let data = body();
        let port = spawn_server(data.clone(), true);
        let client = crate::client::build_client_default();
        let dest = tmpfile("single.bin");
        let _ = std::fs::remove_file(&dest);
        let n = download(
            &client,
            DownloadRequest::new(format!("http://127.0.0.1:{port}/f"), &dest)
                .expected_size(data.len() as u64),
            Box::new(|_, _| true),
        )
        .await
        .unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
    }

    #[tokio::test]
    async fn ranged_chunked_single_download() {
        // CDN 限制单次 Range 跨度时：单连接也必须拆成多个有界 Range（百度大文件场景）
        let data = body();
        let port = spawn_server(data.clone(), true);
        let client = crate::client::build_client_default();
        let dest = tmpfile("ranged.bin");
        let _ = std::fs::remove_file(&dest);
        let n = download(
            &client,
            DownloadRequest::new(format!("http://127.0.0.1:{port}/f"), &dest)
                .expected_size(data.len() as u64)
                .max_range_span(8 * 1024),
            Box::new(|_, _| true),
        )
        .await
        .unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
    }

    #[tokio::test]
    async fn ranged_chunked_segmented_download() {
        // 多段下载：每段内部再按 max_range_span 拆块
        let data = body();
        let port = spawn_server(data.clone(), true);
        let client = crate::client::build_client_default();
        let dest = tmpfile("ranged-seg.bin");
        let _ = std::fs::remove_file(&dest);
        let n = download(
            &client,
            DownloadRequest::new(format!("http://127.0.0.1:{port}/f"), &dest)
                .expected_size(data.len() as u64)
                .segments(4)
                .max_range_span(8 * 1024),
            Box::new(|_, _| true),
        )
        .await
        .unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
    }

    #[tokio::test]
    async fn segmented_download() {
        let data = body();
        let port = spawn_server(data.clone(), true);
        let client = crate::client::build_client_default();
        let dest = tmpfile("seg.bin");
        let _ = std::fs::remove_file(&dest);
        let n = download(
            &client,
            DownloadRequest::new(format!("http://127.0.0.1:{port}/f"), &dest)
                .expected_size(data.len() as u64)
                .segments(4),
            Box::new(|_, _| true),
        )
        .await
        .unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert!(!part_path(&dest).exists());
    }

    #[tokio::test]
    async fn resumed_segmented_download_keeps_existing_ranges() {
        // task-30：多段中断保留 .part.N；重试从各段已写偏移续传并正确合并。
        let data = body();
        let port = spawn_server(data.clone(), true);
        let client = crate::client::build_client_default();
        let dest = tmpfile("resume-seg.bin");
        for i in 0..4 {
            let _ = std::fs::remove_file(seg_part_path(&dest, i));
        }
        let _ = std::fs::remove_file(&dest);
        let total = data.len() as u64;
        let n = 2usize; // 100_000 / 256KiB → min 2
        let seg_size = total / n as u64;
        std::fs::write(seg_part_path(&dest, 0), &data[..20_000]).unwrap();
        std::fs::write(seg_part_path(&dest, 1), &data[seg_size as usize..seg_size as usize + 10_000]).unwrap();
        let mut req = DownloadRequest::new(format!("http://127.0.0.1:{port}/f"), &dest)
            .expected_size(total)
            .segments(4);
        req.segment_threshold = 0;
        let n_done = download(&client, req, Box::new(|_, _| true)).await.unwrap();
        assert_eq!(n_done, total);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        for i in 0..n {
            assert!(!seg_part_path(&dest, i).exists());
        }
    }

    #[tokio::test]
    async fn resume_from_part() {
        let data = body();
        let port = spawn_server(data.clone(), true);
        let client = crate::client::build_client_default();
        let dest = tmpfile("resume.bin");
        let _ = std::fs::remove_file(&dest);
        // 预置一半
        let part = part_path(&dest);
        std::fs::write(&part, &data[..40_000]).unwrap();
        let n = download(
            &client,
            DownloadRequest::new(format!("http://127.0.0.1:{port}/f"), &dest)
                .expected_size(data.len() as u64),
            Box::new(|_, _| true),
        )
        .await
        .unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
    }

    #[tokio::test]
    async fn cancel_keeps_part() {
        let data = body();
        let port = spawn_server(data.clone(), true);
        let client = crate::client::build_client_default();
        let dest = tmpfile("cancel.bin");
        let _ = std::fs::remove_file(&dest);
        let r = download(
            &client,
            DownloadRequest::new(format!("http://127.0.0.1:{port}/f"), &dest),
            Box::new(|done, _| done < 10),
        )
        .await;
        assert!(matches!(r, Err(Error::Canceled(_))));
        assert!(part_path(&dest).exists());
    }
}
