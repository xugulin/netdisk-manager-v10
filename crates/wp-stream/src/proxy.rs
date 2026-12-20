//! 本地 HTTP 流代理（T12）+ 磁盘预读缓存（T13）+ 链接过期热换（T14）。
//!
//! 播放器只看到 `http://127.0.0.1:<port>/s/<token>`：
//! * 收到 `Range` 请求 → 查磁盘分块缓存 → 命中直接本地返回；
//! * 未命中 → 按块向 `DirectLink` 拉取（头注入），边缓存边回给播放器；
//! * 后台预读：从播放位置起预取 `readahead_bytes` 窗口（多连接，默认 2）；
//!   `prefetch_all=true`（默认）时不再受窗口上限约束，循环覆盖全文件缺失块直到缓存完整
//!   （先当前位置及之后，再回头补 seek 前缺失块；失败/被 seek 取消的块退避重试）；
//! * 上游 401/403/410、超时/网络错误、或 `expire_at` 将到 → 重新 `direct_link`，
//!   从**当前块起始偏移**续传（每块最多换链 `max_link_restarts` 次，默认 3）。
//!
//! HTTP 细节：
//! * 支持 `GET`/`HEAD`；单段 `Range`（`bytes=a-b` / `a-` / `-N`）；多段返回 `400`（明确不支持）；
//! * 命中返回 `206 + Content-Range`，`Accept-Ranges: bytes` 透传语义；越界返回 `416`；
//! * 支持 HTTP/1.1 keep-alive（同连接可连续多个 Range 请求，seek 时不重复建连）；
//! * 仅监听 `127.0.0.1`，用随机 token 路径做访问控制（不监听 0.0.0.0）。

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use wp_core::model::DirectLink;
use wp_core::{Error, Result};

use crate::cache::{CacheConfig, CacheEntry, CacheManager, ChunkState};
use crate::range::{self, RangeError};
use crate::upstream::{LinkProvider, UpstreamClient, UpstreamConfig};
use crate::{StreamConfig, StreamHandle, StreamStats};

/// 请求头上限。
const MAX_HEADER_BYTES: usize = 32 * 1024;
/// 读请求头的超时（防慢速连接占住任务）。
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// 预读调度 tick。
const PREFETCH_TICK: Duration = Duration::from_millis(100);
/// prefetch_all 模式下预读块失败后的重试退避基数（连续失败指数增长）。
const PREFETCH_RETRY_BASE_MS: u64 = 200;
/// prefetch_all 模式下预读失败重试退避上限。
const PREFETCH_RETRY_MAX_MS: u64 = 3_000;
/// 播放器优先块最多让后台预读让路多久（毫秒）。
///
/// 优先块在请求结束（含出错/客户端断开）时会由 [`PriorityGuard`] 清除，所以正常情况下不会
/// 永久跳过；这个上限只是极端兜底（客户端一直不读导致请求 handler 永久阻塞）。
/// 取值需覆盖慢链路 bootstrap（默认 1MB，0.05–0.5Mbps 下约 20–160s 量级），避免预读在
/// bootstrap 尚未结束时又去整块下载同一块（重复下载 1MB + 与首字节抢带宽）。
/// 播放器自己 `ensure_chunk` 期间块是 `Loading`，预读本来也不会重复下载。
const PRIORITY_HOLD_MS: u64 = 180_000;
/// 链接到期前提前换链的窗口（Lead 要求 30–60s，取 45s）。
const LINK_EXPIRE_MARGIN_SECS: i64 = 45;
/// keep-alive 单连接最多复用请求数。
const MAX_REQUESTS_PER_CONN: usize = 1000;

/// 生效配置（把 [`StreamConfig`] 收敛到合法范围）。
#[derive(Debug, Clone, Copy)]
struct EffectiveConfig {
    chunk_bytes: u64,
    readahead_bytes: u64,
    parallel_fetches: usize,
    max_link_restarts: usize,
    /// 弱网自适应分块/首字节（task-18）
    adaptive_chunk: bool,
    /// 冷读首字节引导块大小（0 = 关闭引导，恢复旧语义）
    startup_first_bytes: u64,
    /// seek 时暂停后台预读
    seek_priority: bool,
    /// seek 后预读暂停时长（毫秒）
    seek_pause_ms: u64,
    /// 低于该带宽（Mbps）判为弱网
    adaptive_weak_mbps: f64,
    /// 弱网时预读窗口上限
    weak_readahead_bytes: u64,
    /// 持续缓存至全文件完成（task-29）
    prefetch_all: bool,
    /// 权限类 4xx 连续失败熔断阈值（0 = 关闭，task-21）
    failure_breaker_threshold: usize,
    /// Per-chunk Range split count (Xunlei CDN throttles each connection).
    range_split: usize,
}

impl EffectiveConfig {
    fn from(config: &StreamConfig) -> Self {
        let adaptive = config.adaptive_chunk;
        Self {
            chunk_bytes: config.chunk_bytes.max(1),
            readahead_bytes: config.readahead_bytes,
            parallel_fetches: config.parallel_fetches.max(1),
            max_link_restarts: config.max_link_restarts,
            adaptive_chunk: adaptive,
            startup_first_bytes: if adaptive {
                config.startup_first_bytes
            } else {
                0
            },
            seek_priority: config.seek_priority,
            seek_pause_ms: config.seek_pause_ms.max(50),
            adaptive_weak_mbps: config.adaptive_weak_mbps.max(0.0),
            weak_readahead_bytes: config.weak_readahead_bytes,
            prefetch_all: config.prefetch_all,
            failure_breaker_threshold: config.failure_breaker_threshold,
            range_split: 1,
        }
    }
}

/// 代理共享状态（含监听端口与会话表）。
pub(crate) struct ProxyInner {
    cfg: EffectiveConfig,
    client: UpstreamClient,
    cache: Arc<CacheManager>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    shutdown: Arc<AtomicBool>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    port: u16,
}

impl ProxyInner {
    /// 绑定 `127.0.0.1:0` 并启动 accept 循环。
    pub(crate) async fn start(config: &StreamConfig) -> Result<Arc<Self>> {
        let cfg = EffectiveConfig::from(config);
        let cache_dir = if config.cache_dir.as_os_str().is_empty() {
            std::env::temp_dir().join("wp-stream-cache")
        } else {
            config.cache_dir.clone()
        };
        let cache = CacheManager::new(CacheConfig {
            dir: cache_dir,
            chunk_bytes: cfg.chunk_bytes,
            max_bytes: config.max_cache_bytes,
        })?;
        let client = UpstreamClient::new(UpstreamConfig {
            connect_timeout: Duration::from_secs(config.connect_timeout_secs.max(1)),
            read_timeout: Duration::from_secs(config.request_timeout_secs.max(1)),
        })?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| Error::other(format!("绑定本地流代理端口失败：{e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| Error::other(format!("读取本地代理端口失败：{e}")))?
            .port();
        let inner = Arc::new(Self {
            cfg,
            client,
            cache,
            sessions: Mutex::new(HashMap::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
            accept_task: Mutex::new(None),
            port,
        });
        let me = inner.clone();
        let accept_handle = tokio::spawn(async move { accept_loop(me, listener).await });
        if let Ok(mut slot) = inner.accept_task.lock() {
            *slot = Some(accept_handle);
        }
        wp_core::log_info!("wp-stream", "本地流代理已启动：127.0.0.1:{port}");
        Ok(inner)
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn session_count(&self) -> usize {
        self.sessions.lock().map(|s| s.len()).unwrap_or(0)
    }

    /// 为网盘文件打开流：取直链 → 确定大小 → 建缓存项 → 注册会话并启动预读。
    pub(crate) async fn open(
        &self,
        provider: Arc<dyn LinkProvider>,
        remote_path: &str,
    ) -> Result<StreamHandle> {
        let link = provider.direct_link(remote_path).await?;
        self.open_with_link(provider, remote_path, link).await
    }

    /// 用已取到的直链打开流（不再请求 `direct_link`；HLS 直链仍返回 direct 句柄）。
    pub(crate) async fn open_with_link(
        &self,
        provider: Arc<dyn LinkProvider>,
        remote_path: &str,
        link: DirectLink,
    ) -> Result<StreamHandle> {
        let display = if link.file_name.is_empty() {
            wp_core::util::base_name(remote_path)
        } else {
            link.file_name.clone()
        };
        // HLS/m3u8（如夸克大文件云端转码）：代理不重写播放列表/分片，直接把原始 URL+headers
        // 交给播放器直连（mpv 支持 --http-header-fields 注入鉴权头）。
        if link.is_hls {
            wp_core::log_info!("wp-stream", "HLS 直连（不走 Range 代理）：{display}");
            return Ok(StreamHandle {
                url: link.url,
                token: String::new(),
                display,
                total_bytes: link.size,
                direct: true,
                headers: link.headers,
            });
        }
        let total = if link.size > 0 {
            link.size
        } else {
            resolve_size(&self.client, &link).await?
        };
        let cache = self.cache.open(&provider.cache_key(), remote_path, total)?;
        let token = wp_core::util::random_hex(16);
        let content_type = content_type_for(&display).to_string();
        // Xunlei non-VIP throttles each connection (~0.14MB/s); splitting each 4MB chunk
        // into 4x1MB concurrent ranges lets 4 prefetch chunks use 16 connections and
        // raises aggregate throughput ~6x (measured 0.14 -> 0.93MB/s single/multi), while
        // also letting the first playback chunk complete ~4x sooner.
        // Baidu (almost no multi-connection gain) and Guangya (already line-rate) stay unchanged.
        let mut sess_cfg = self.cfg;
        let url_lower = link.url.to_ascii_lowercase();
        if url_lower.contains("xunlei.com") || url_lower.contains("xunlei.cn") {
            sess_cfg.range_split = 4;
            // 4 sub-ranges per chunk; cap prefetch to 2 chunks => at most ~8-12 connections,
            // enough to aggregate Xunlei's per-connection cap without triggering 403 storms.
            sess_cfg.parallel_fetches = sess_cfg.parallel_fetches.min(2);
        }
        let session = Arc::new(Session {
            display: display.clone(),
            remote_path: remote_path.to_string(),
            provider,
            cache,
            client: self.client.clone(),
            cfg: sess_cfg,
            total,
            content_type,
            link: AsyncMutex::new(LinkState {
                link,
                generation: 0,
            }),
            position: AtomicU64::new(0),
            downloaded: AtomicU64::new(0),
            served: AtomicU64::new(0),
            restarts: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            seek_gen: AtomicU64::new(0),
            prefetch_pause_until_ms: AtomicU64::new(0),
            priority_chunk: AtomicU64::new(u64::MAX),
            priority_since_ms: AtomicU64::new(0),
            prefetch_failures: AtomicU64::new(0),
            prefetch_backoff_until_ms: AtomicU64::new(0),
            prefetch_task: Mutex::new(None),
            weak: AtomicBool::new(false),
            effective_readahead: AtomicU64::new(sess_cfg.readahead_bytes),
            bootstrap_mbps: AtomicU64::new(0f64.to_bits()),
            seek_pauses: AtomicU64::new(0),
            bootstrap_bytes: AtomicU64::new(0),
            fatal: AtomicBool::new(false),
            fatal_reason: Mutex::new(None),
            consecutive_failures: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            started: Instant::now(),
        });
        session.spawn_prefetch();
        {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| Error::other("会话表锁中毒"))?;
            sessions.insert(token.clone(), session);
        }
        Ok(StreamHandle {
            url: format!("http://127.0.0.1:{}/s/{}", self.port, token),
            token,
            display,
            total_bytes: total,
            direct: false,
            headers: Vec::new(),
        })
    }

    pub(crate) fn stats(&self, token: &str) -> Option<StreamStats> {
        self.sessions
            .lock()
            .ok()
            .and_then(|s| s.get(token).cloned())
            .map(|s| s.stats())
    }

    /// 当前会话的缓存快照（供 AI 字幕缓存直取复用）。
    pub(crate) fn cache_snapshot(&self, token: &str) -> Option<crate::CacheSnapshot> {
        let session = self.sessions.lock().ok()?.get(token).cloned()?;
        let cache = &session.cache;
        let n = cache.chunk_count();
        let ready = (0..n)
            .map(|i| matches!(cache.chunk_state(i), crate::cache::ChunkState::Ready))
            .collect();
        Some(crate::CacheSnapshot {
            data_path: cache.data_path().to_path_buf(),
            total: cache.total(),
            chunk_bytes: cache.chunk_bytes(),
            ready,
        })
    }

    pub(crate) fn close(&self, token: &str) {
        let removed = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.remove(token));
        if let Some(session) = removed {
            session.closed.store(true, Ordering::Relaxed);
            // 代次 +1：让已 spawn 但还没开始下载的预读任务按「已取消」退出（不再写缓存）。
            session.seek_gen.fetch_add(1, Ordering::Relaxed);
            session.stop_prefetch();
            if session.cache.is_complete() {
                // task-29：整文件缓存完成后 close（GUI 随即切本地播放 `.data`）：
                // 自动固定「最近完成」的缓存，保护它不被下一次 open 的 LRU 清理删掉/留孤儿。
                self.cache.pin_latest_completed(session.cache.data_path());
                wp_core::log_info!(
                    "wp-stream",
                    "整文件缓存已完成并固定为最近完成缓存：{}",
                    session.cache.data_path().display()
                );
            }
            wp_core::log_debug!("wp-stream", "关闭流会话：{}（{}）", token, session.display);
        }
    }

    /// 固定某个缓存数据文件（正在本地播放的 `.data`），使其不被 LRU 清理。
    pub(crate) fn pin_cache(&self, data_path: &std::path::Path) -> bool {
        self.cache.pin_path(data_path)
    }

    /// 解除固定（停止本地播放/切换文件时调用）；超限时会立即做一次 LRU 清理。
    pub(crate) fn unpin_cache(&self, data_path: &std::path::Path) -> bool {
        self.cache.unpin_path(data_path)
    }

    /// 该缓存数据文件当前是否受保护（显式 pin 或最近完成自动 pin）。
    pub(crate) fn is_cache_pinned(&self, data_path: &std::path::Path) -> bool {
        self.cache.is_pinned(data_path)
    }

    /// 同步关闭全部会话（Drop 里也能调用）。
    pub(crate) fn close_all_sync(&self) {
        if let Ok(mut sessions) = self.sessions.lock() {
            for (_, session) in sessions.drain() {
                session.closed.store(true, Ordering::Relaxed);
                session.seek_gen.fetch_add(1, Ordering::Relaxed);
                session.stop_prefetch();
            }
        }
        self.shutdown.store(true, Ordering::Relaxed);
    }

    /// 停止代理：关闭会话并跳出 accept 循环。
    pub(crate) async fn shutdown(&self) {
        self.close_all_sync();
        let handle = self
            .accept_task
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

/// HEAD 拿不到大小时，用 `Range: bytes=0-0` 探测总大小。
async fn resolve_size(client: &UpstreamClient, link: &DirectLink) -> Result<u64> {
    if let Ok(raw) = client.head(link).await {
        if raw.is_success() {
            if let Some(n) = raw.content_length {
                if n > 0 {
                    return Ok(n);
                }
            }
        }
    }
    match client.probe_get(link, 0, 0).await {
        Ok(raw) if raw.status == 206 => raw
            .content_range
            .as_deref()
            .and_then(UpstreamClient::parse_content_range_total)
            .ok_or_else(|| Error::other("上游 206 缺少可解析的 Content-Range")),
        Ok(raw) if raw.status == 200 => raw
            .content_length
            .ok_or_else(|| Error::other("上游未返回 Content-Length，无法确定文件大小")),
        Ok(raw) => Err(Error::other(format!(
            "无法确定文件大小：上游 HTTP {} {}",
            raw.status,
            raw.error_snippet.trim()
        ))),
        Err(e) => Err(Error::other(format!("无法确定文件大小：{e}"))),
    }
}

async fn accept_loop(inner: Arc<ProxyInner>, listener: TcpListener) {
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let me = inner.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(me, stream).await {
                        wp_core::log_debug!("wp-stream", "代理连接结束：{e}");
                    }
                });
            }
            Err(e) => {
                if inner.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                wp_core::log_warn!("wp-stream", "accept 失败：{e}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

/// 一条 TCP 连接：循环处理 keep-alive 请求。
async fn handle_connection(inner: Arc<ProxyInner>, stream: TcpStream) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream);
    for _ in 0..MAX_REQUESTS_PER_CONN {
        if inner.shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(req) = read_request(&mut reader).await? else {
            return Ok(());
        };
        let close = dispatch(&inner, reader.get_mut(), &req).await?;
        if close || !req.keep_alive() {
            return Ok(());
        }
    }
    Ok(())
}

/// 解析后的 HTTP 请求。
#[derive(Debug, Default)]
struct HttpRequest {
    method: String,
    target: String,
    version: String,
    headers: HashMap<String, String>,
    malformed: bool,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|s| s.as_str())
    }
    fn keep_alive(&self) -> bool {
        let conn = self.header("connection").unwrap_or("").to_ascii_lowercase();
        if conn.contains("close") {
            return false;
        }
        self.version.eq_ignore_ascii_case("HTTP/1.1") || conn.contains("keep-alive")
    }
}

async fn read_request(reader: &mut BufReader<TcpStream>) -> io::Result<Option<HttpRequest>> {
    let mut line = String::new();
    // 跳过前导空行
    loop {
        line.clear();
        let n = tokio::time::timeout(REQUEST_READ_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "读请求行超时"))??;
        if n == 0 {
            return Ok(None);
        }
        if !line.trim().is_empty() {
            break;
        }
    }
    let mut req = HttpRequest::default();
    let first_line = line.trim_end_matches(['\r', '\n']);
    let mut parts = first_line.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v)) => {
            req.method = m.to_string();
            req.target = t.to_string();
            req.version = v.to_string();
        }
        _ => {
            req.malformed = true;
            return Ok(Some(req));
        }
    }
    let mut total = first_line.len();
    loop {
        line.clear();
        let n = tokio::time::timeout(REQUEST_READ_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "读请求头超时"))??;
        if n == 0 {
            return Ok(None);
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "请求头过大"));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            req.headers
                .insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(Some(req))
}

/// 分发请求；返回 `true` 表示处理完应关闭连接。
async fn dispatch(
    inner: &Arc<ProxyInner>,
    stream: &mut TcpStream,
    req: &HttpRequest,
) -> io::Result<bool> {
    if req.malformed {
        write_text(stream, 400, "Bad Request", "请求行非法", true, false).await?;
        return Ok(true);
    }
    let method = req.method.to_ascii_uppercase();
    if method != "GET" && method != "HEAD" {
        write_text(
            stream,
            405,
            "Method Not Allowed",
            "仅支持 GET / HEAD",
            false,
            false,
        )
        .await?;
        return Ok(true);
    }
    let head_only = method == "HEAD";
    let path = req.target.split('?').next().unwrap_or("");

    // 健康检查（调试/验收脚本用）
    if path == "/healthz" {
        let body = format!(
            "{{\"ok\":true,\"sessions\":{},\"version\":\"{}\"}}",
            inner.session_count(),
            wp_core::APP_VERSION
        );
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Content-Length".to_string(), body.len().to_string()),
        ];
        write_head(stream, 200, "OK", &headers, false).await?;
        if !head_only {
            stream.write_all(body.as_bytes()).await?;
        }
        return Ok(false);
    }

    let Some(token) = path.strip_prefix("/s/") else {
        write_text(
            stream,
            404,
            "Not Found",
            "未知路径（应为 /s/<token>）",
            head_only,
            false,
        )
        .await?;
        return Ok(false);
    };
    if token.is_empty() || token.contains('/') {
        write_text(stream, 404, "Not Found", "token 非法", head_only, false).await?;
        return Ok(false);
    }
    let session = inner
        .sessions
        .lock()
        .map_err(|_| io::Error::other("会话表锁中毒"))?
        .get(token)
        .cloned();
    let Some(session) = session else {
        write_text(
            stream,
            404,
            "Not Found",
            "流会话不存在（可能已关闭）",
            head_only,
            false,
        )
        .await?;
        return Ok(false);
    };
    session
        .serve(stream, head_only, req.header("range"), req.keep_alive())
        .await?;
    Ok(false)
}

/// 写响应头。
async fn write_head(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    close: bool,
) -> io::Result<()> {
    let mut head = String::with_capacity(256);
    head.push_str(&format!("HTTP/1.1 {status} {reason}\r\n"));
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if close {
        head.push_str("Connection: close\r\n");
    } else {
        head.push_str("Connection: keep-alive\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await
}

/// 直接回一个带文本 body 的错误/提示响应。
async fn write_text(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    msg: &str,
    head_only: bool,
    _keep_alive: bool,
) -> io::Result<()> {
    let headers = vec![
        (
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        ),
        ("Content-Length".to_string(), msg.len().to_string()),
        ("Cache-Control".to_string(), "no-store".to_string()),
    ];
    write_head(stream, status, reason, &headers, true).await?;
    if !head_only {
        stream.write_all(msg.as_bytes()).await?;
        stream.flush().await?;
    }
    Ok(())
}

/// 一个打开中的流会话。
pub(crate) struct Session {
    display: String,
    remote_path: String,
    provider: Arc<dyn LinkProvider>,
    cache: Arc<CacheEntry>,
    client: UpstreamClient,
    cfg: EffectiveConfig,
    total: u64,
    content_type: String,
    /// 当前直链 + 代次（换链时 +1，用于去重并发换链）。
    link: AsyncMutex<LinkState>,
    /// 播放器已读到的位置（预读窗口起点，字节）。
    position: AtomicU64,
    /// 累计从上游下载字节。
    downloaded: AtomicU64,
    /// 累计回给播放器字节。
    served: AtomicU64,
    /// 换链次数。
    restarts: AtomicU64,
    /// 错误次数。
    errors: AtomicU64,
    /// seek/预读代次：客户端跳转时 +1，旧预读任务据此取消（task-18）。
    seek_gen: AtomicU64,
    /// 预读暂停截止（相对 started 的毫秒；now < 该值时预读不发起新下载）。
    prefetch_pause_until_ms: AtomicU64,
    /// 播放器当前正在等待的块（u64::MAX = 无）。
    priority_chunk: AtomicU64,
    /// 播放器优先块被设置的时间（相对 started 的毫秒；让路超时判定用）。
    priority_since_ms: AtomicU64,
    /// prefetch_all 模式下连续预读失败次数（任一预读成功清零；退避用）。
    prefetch_failures: AtomicU64,
    /// prefetch_all 模式下退避截止时间（相对 started 的毫秒；0 = 无退避）。
    prefetch_backoff_until_ms: AtomicU64,
    /// 后台预读循环任务句柄：关闭会话时 abort，使预读立即停止并释放 Session 引用
    /// （否则循环可能还在 PREFETCH_TICK sleep 里多活 ≤100ms，拖住缓存 Arc 让 LRU 误判为使用中）。
    prefetch_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// 是否观测到弱网（首字节引导带宽低于阈值）。
    weak: AtomicBool,
    /// 本会话实际预读窗口（弱网会降级为 weak_readahead_bytes）。
    effective_readahead: AtomicU64,
    /// 最近一次首字节引导实测带宽（f64 bits，Mbps）。
    bootstrap_mbps: AtomicU64,
    /// seek 暂停预读次数（诊断）。
    seek_pauses: AtomicU64,
    /// 首字节引导累计发送字节（诊断）。
    bootstrap_bytes: AtomicU64,
    /// 是否已熔断（上游权限类 4xx 连续失败，task-21）。
    fatal: AtomicBool,
    /// 熔断原因（可读；GUI 直接展示）。
    fatal_reason: Mutex<Option<String>>,
    /// 连续失败的块数（任一成功块清零，task-21）。
    consecutive_failures: AtomicU64,
    closed: AtomicBool,
    started: Instant,
}

struct LinkState {
    link: DirectLink,
    generation: u64,
}

/// 上游单段拉取的失败分类（task-21：只有权限类 4xx 才计入熔断）。
#[derive(Debug, Clone)]
enum FetchFailure {
    /// 权限类 4xx（401/403/410）最终失败 → 计入连续失败块
    Permission { status: u16, snippet: String },
    /// 其它失败（网络/超时/416/5xx 等）→ 不熔断
    Other(String),
    /// 预读被 seek 取消 → 不计错误/不熔断
    Canceled(String),
}

impl std::fmt::Display for FetchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchFailure::Permission { status, snippet } => {
                write!(f, "上游权限失败 HTTP {status}：{snippet}")
            }
            FetchFailure::Other(s) => write!(f, "{s}"),
            FetchFailure::Canceled(s) => write!(f, "{s}"),
        }
    }
}

/// 请求级优先块守卫：请求结束（含错误返回 / 客户端断开）时清除自己设置的优先块。
///
/// 用 compare_exchange 只清「仍是自己设置的块」，不会误清并发新请求设置的优先块。
struct PriorityGuard<'a> {
    session: &'a Session,
    idx: u64,
}

impl Drop for PriorityGuard<'_> {
    fn drop(&mut self) {
        let _ = self.session.priority_chunk.compare_exchange(
            self.idx,
            u64::MAX,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

impl Session {
    fn stats(&self) -> StreamStats {
        let downloaded = self.downloaded.load(Ordering::Relaxed);
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        StreamStats {
            buffered_bytes: self.cache.buffered_bytes(),
            total_bytes: self.total,
            downloaded_bytes: downloaded,
            bitrate_bps: downloaded as f64 * 8.0 / secs,
            upstream_restarts: self.restarts.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            complete: self.cache.is_complete(),
            weak_network: self.weak.load(Ordering::Relaxed),
            effective_readahead_bytes: self.effective_readahead.load(Ordering::Relaxed),
            seek_pauses: self.seek_pauses.load(Ordering::Relaxed),
            bootstrap_bytes: self.bootstrap_bytes.load(Ordering::Relaxed),
            bootstrap_mbps: f64::from_bits(self.bootstrap_mbps.load(Ordering::Relaxed)),
            fatal: self.fatal.load(Ordering::Relaxed),
            fatal_reason: self
                .fatal_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_default(),
            consecutive_failures: self.consecutive_failures.load(Ordering::Relaxed),
        }
    }

    /// 处理一次 GET/HEAD（Range 可选）。
    ///
    /// task-18 首字节优化：自适应开启时**先回响应头**，再用 `startup_first_bytes` 小块直发首字节，
    /// 之后按 `chunk_bytes` 稳定分块（旧语义=首块就绪才回头，仅在 `adaptive_chunk=false` 保留）。
    async fn serve(
        self: &Arc<Self>,
        stream: &mut TcpStream,
        head_only: bool,
        range_header: Option<&str>,
        keep_alive: bool,
    ) -> io::Result<()> {
        // task-21：已熔断 → 直接可读 502，不再发起任何上游请求（治理重试风暴）
        if self.fatal.load(Ordering::Relaxed) {
            let reason = self.fatal_reason_text();
            return write_text(
                stream,
                502,
                "Bad Gateway",
                &format!("上游持续拒绝（已熔断）：{reason}"),
                head_only,
                false,
            )
            .await;
        }
        // 1) Range 解析/求值
        let mut range: Option<(u64, u64)> = None;
        if let Some(value) = range_header {
            match range::parse_range_header(value) {
                Ok(spec) => match range::resolve_range(spec, self.total) {
                    Ok((s, e)) => range = Some((s, e)),
                    Err(_) => {
                        self.errors.fetch_add(1, Ordering::Relaxed);
                        return write_416(stream, self.total, keep_alive).await;
                    }
                },
                Err(RangeError::MultiUnsupported) => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    return write_text(
                        stream,
                        400,
                        "Bad Request",
                        "不支持多段 Range（wp-stream 仅服务单段：bytes=a-b / a- / -N）",
                        head_only,
                        keep_alive,
                    )
                    .await;
                }
                Err(e) => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    return write_text(
                        stream,
                        400,
                        "Bad Request",
                        &e.to_string(),
                        head_only,
                        keep_alive,
                    )
                    .await;
                }
            }
        }
        let (start, end, partial) = match range {
            Some((s, e)) => (s, e, true),
            None => (0, self.total.saturating_sub(1), false),
        };
        let len = if self.total == 0 { 0 } else { end - start + 1 };

        // 2) 记录播放位置 + seek 让路（暂停后台预读）。
        //    守卫在整个 serve 期间存活：无论正常结束、上游出错还是客户端断开，
        //    都会释放本请求设置的优先块（否则 bootstrap 直发等路径会把优先块永久留在跳过集）。
        let _priority_guard = if !head_only && self.total > 0 {
            Some(self.note_request(start))
        } else {
            None
        };

        // 3) 旧语义（自适应关闭）：先确保首块就绪，上游错误能干净回 502。
        if !head_only && self.total > 0 && !self.cfg.adaptive_chunk {
            let first_chunk = start / self.cache.chunk_bytes().max(1);
            if let Err(e) = self.ensure_chunk(first_chunk).await {
                self.errors.fetch_add(1, Ordering::Relaxed);
                wp_core::log_warn!("wp-stream", "首块拉取失败（{}）：{e}", self.display);
                return write_text(
                    stream,
                    502,
                    "Bad Gateway",
                    &format!("上游读取失败：{e}"),
                    false,
                    false,
                )
                .await;
            }
        }

        // 4) 响应头（自适应开启时立即回 headers，不等首块）
        let mut headers: Vec<(String, String)> = vec![
            ("Content-Type".to_string(), self.content_type.clone()),
            ("Accept-Ranges".to_string(), "bytes".to_string()),
            ("Cache-Control".to_string(), "no-store".to_string()),
            ("Server".to_string(), "wp-stream".to_string()),
            ("X-WP-Stream-Total".to_string(), self.total.to_string()),
        ];
        if partial && self.total > 0 {
            headers.push((
                "Content-Range".to_string(),
                range::content_range(start, end, self.total),
            ));
        }
        headers.push(("Content-Length".to_string(), len.to_string()));
        let (status, reason) = if self.total == 0 {
            (200, "OK")
        } else if partial {
            (206, "Partial Content")
        } else {
            (200, "OK")
        };
        write_head(stream, status, reason, &headers, !keep_alive).await?;
        if head_only || self.total == 0 {
            stream.flush().await?;
            return Ok(());
        }

        // 5) 首字节引导：冷读/seek 到未缓存块时，先直发一小段（不整块等待）
        let chunk_bytes = self.cache.chunk_bytes().max(1);
        let first_chunk = start / chunk_bytes;
        let mut pos = start;
        if self.cfg.adaptive_chunk
            && self.cfg.startup_first_bytes > 0
            && !matches!(self.cache.chunk_state(first_chunk), ChunkState::Ready)
        {
            let want = (end - start + 1).min(self.cfg.startup_first_bytes);
            if want > 0 {
                match self.bootstrap_stream(stream, start, start + want - 1).await {
                    Ok(sent) => pos = start + sent as u64,
                    Err(e) => {
                        wp_core::log_debug!("wp-stream", "首字节引导失败，回退分块等待（{e}）")
                    }
                }
            }
        }
        // 6) 剩余部分走缓存分块流（确保块就绪后从磁盘顺序读）
        if pos <= end {
            self.stream_range(stream, pos, end).await
        } else {
            stream.flush().await
        }
    }

    /// 记录一次客户端读取：更新播放位置；明显跳转时暂停后台预读、把目标块设为优先。
    /// 返回的守卫在本请求结束时清除优先块（只清自己设置的那个，避免覆盖并发请求）。
    fn note_request(&self, start: u64) -> PriorityGuard<'_> {
        let chunk_bytes = self.cache.chunk_bytes().max(1);
        let prev = self.position.swap(start, Ordering::Relaxed);
        let idx = start / chunk_bytes;
        let now = self.started.elapsed().as_millis() as u64;
        self.priority_since_ms.store(now, Ordering::Relaxed);
        self.priority_chunk.store(idx, Ordering::Relaxed);
        let jump = prev.abs_diff(start);
        if self.cfg.seek_priority && jump > chunk_bytes {
            self.seek_gen.fetch_add(1, Ordering::Relaxed);
            let pause = if self.weak.load(Ordering::Relaxed) {
                self.cfg.seek_pause_ms.saturating_mul(2)
            } else {
                self.cfg.seek_pause_ms
            };
            self.prefetch_pause_until_ms
                .store(now.saturating_add(pause), Ordering::Relaxed);
            self.seek_pauses.fetch_add(1, Ordering::Relaxed);
            wp_core::log_debug!("wp-stream", "seek 到 {start}，暂停后台预读 {pause}ms");
        }
        PriorityGuard { session: self, idx }
    }

    /// 「先回 headers 再流式回正文」的首字节引导：直接向上游取一小段（不经缓存），
    /// 同时用实测带宽识别弱网并降级本会话预读窗口。
    async fn bootstrap_stream(
        &self,
        stream: &mut TcpStream,
        start: u64,
        end: u64,
    ) -> io::Result<usize> {
        let t0 = Instant::now();
        let bytes = self
            .fetch_range_bytes(start, end, None)
            .await
            .map_err(|e| io::Error::other(format!("首字节引导失败：{e}")))?;
        let n = bytes.len();
        let mbps = n as f64 * 8.0 / t0.elapsed().as_secs_f64().max(0.001) / 1_000_000.0;
        self.bootstrap_mbps.store(mbps.to_bits(), Ordering::Relaxed);
        self.bootstrap_bytes.fetch_add(n as u64, Ordering::Relaxed);
        self.downloaded.fetch_add(n as u64, Ordering::Relaxed);
        stream.write_all(&bytes).await?;
        if self.cfg.adaptive_chunk
            && mbps < self.cfg.adaptive_weak_mbps
            && !self.weak.swap(true, Ordering::Relaxed)
        {
            let eff = self.cfg.weak_readahead_bytes.min(self.cfg.readahead_bytes);
            self.effective_readahead.store(eff, Ordering::Relaxed);
            wp_core::log_info!(
                "wp-stream",
                "观测到弱网（首字节带宽 {mbps:.1}Mbps < {:.1}Mbps），预读窗口降级为 {}MB",
                self.cfg.adaptive_weak_mbps,
                eff / (1024 * 1024)
            );
        }
        Ok(n)
    }

    async fn stream_range(
        self: &Arc<Self>,
        stream: &mut TcpStream,
        start: u64,
        end: u64,
    ) -> io::Result<()> {
        let chunk_bytes = self.cache.chunk_bytes().max(1);
        let mut pos = start;
        let mut buf = vec![0u8; 64 * 1024];
        while pos <= end {
            let idx = pos / chunk_bytes;
            self.ensure_chunk(idx)
                .await
                .map_err(|e| io::Error::other(format!("上游读取失败：{e}")))?;
            // 播放器已拿到目标块 → 解除 seek 暂停，恢复后台预读
            if self
                .priority_chunk
                .compare_exchange(idx, u64::MAX, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                self.prefetch_pause_until_ms.store(0, Ordering::Relaxed);
            }
            let (cs, ce) = self
                .cache
                .chunk_range(idx)
                .ok_or_else(|| io::Error::other("缓存块越界"))?;
            let read_start = pos.max(cs);
            let read_end = end.min(ce);
            let mut off = read_start;
            while off <= read_end {
                let want = ((read_end - off + 1) as usize).min(buf.len());
                let n = self
                    .cache
                    .read_at(off, &mut buf[..want])
                    .await
                    .map_err(|e| io::Error::other(format!("读缓存失败：{e}")))?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "缓存读到的字节数不足",
                    ));
                }
                stream.write_all(&buf[..n]).await?;
                off += n as u64;
                self.served.fetch_add(n as u64, Ordering::Relaxed);
                self.position.store(off, Ordering::Relaxed);
            }
            pos = read_end + 1;
        }
        stream.flush().await
    }

    // ───────────────────────── 缓存/上游 ─────────────────────────

    async fn ensure_chunk(self: &Arc<Self>, idx: u64) -> Result<()> {
        self.ensure_chunk_gen(idx, None).await
    }

    /// `gen = Some(预读代次)`：任务开始前校验代次，seek 后旧预读任务自动取消（task-18）。
    async fn ensure_chunk_gen(self: &Arc<Self>, idx: u64, gen: Option<u64>) -> Result<()> {
        let me = self.clone();
        self.cache
            .ensure_chunk(
                idx,
                move || async move { me.download_chunk(idx, gen).await },
            )
            .await
    }

    async fn download_chunk(self: &Arc<Self>, idx: u64, gen: Option<u64>) -> Result<()> {
        let Some((start, end)) = self.cache.chunk_range(idx) else {
            return Err(Error::other(format!("缓存块越界：{idx}")));
        };
        if let Some(g) = gen {
            if g != self.seek_gen.load(Ordering::Relaxed) {
                return Err(Error::Canceled("预读任务已被 seek 取消".into()));
            }
        }
        let split = self.cfg.range_split.max(1);
        let range_result = if split > 1 && end.saturating_sub(start) + 1 >= 2 * 1024 * 1024 {
            self.fetch_range_split(start, end, split, gen).await
        } else {
            self.fetch_range_bytes(start, end, gen).await
        };
        let data = match range_result {
            Ok(d) => d,
            Err(FetchFailure::Canceled(m)) => return Err(Error::Canceled(m)),
            Err(FetchFailure::Permission { status, snippet }) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
                let msg = self.record_permission_failure(status, &snippet);
                return Err(Error::other(msg));
            }
            Err(FetchFailure::Other(m)) => return Err(Error::other(m)),
        };
        let n = data.len() as u64;
        self.cache.write_chunk(idx, data).await?;
        self.downloaded.fetch_add(n, Ordering::Relaxed);
        // 成功块清零连续失败计数（熔断只针对「连续」失败）
        self.consecutive_failures.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// 记录一次「权限类 4xx」块失败；达到阈值则熔断并返回可读原因。
    fn record_permission_failure(&self, status: u16, snippet: &str) -> String {
        let n = self.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;
        let threshold = self.cfg.failure_breaker_threshold;
        if threshold == 0 {
            return format!("上游权限失败 HTTP {status}（熔断已关闭）：{snippet}");
        }
        if (n as usize) < threshold {
            return format!("上游权限失败 HTTP {status}（连续 {n}/{threshold} 块）：{snippet}");
        }
        if !self.fatal.swap(true, Ordering::Relaxed) {
            let brief: String = snippet
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            let reason = if brief.is_empty() {
                format!("上游持续拒绝 HTTP {status}（已熔断）")
            } else {
                format!("上游持续拒绝 HTTP {status}（已熔断）：{brief}")
            };
            if let Ok(mut w) = self.fatal_reason.lock() {
                *w = Some(reason.clone());
            }
            // 停止预读 / 取消在途预读任务（代次 + 暂停到永远）
            self.seek_gen.fetch_add(1, Ordering::Relaxed);
            self.prefetch_pause_until_ms
                .store(u64::MAX, Ordering::Relaxed);
            wp_core::log_warn!("wp-stream", "上游连续 {n} 块权限失败，会话熔断：{reason}");
        }
        self.fatal_reason_text()
    }

    fn fatal_reason_text(&self) -> String {
        self.fatal_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "上游持续拒绝".to_string())
    }

    /// 上游单段 Range 拉取（带换链重试；`gen` 用于预读取消检查）。
    /// 失败按 [`FetchFailure`] 分类，供调用方决定是否计入熔断。
    /// Split one chunk into concurrent sub-ranges (per-connection throttled CDNs).
    async fn fetch_range_split(
        self: &Arc<Self>,
        start: u64,
        end: u64,
        split: usize,
        gen: Option<u64>,
    ) -> std::result::Result<Vec<u8>, FetchFailure> {
        let len = end - start + 1;
        let parts = split.clamp(2, 8) as u64;
        let part = (len + parts - 1) / parts;
        if part == 0 {
            return self.fetch_range_bytes(start, end, gen).await;
        }
        let mut handles = Vec::new();
        for i in 0..parts {
            let s = start + i * part;
            if s > end {
                break;
            }
            let e = (s + part - 1).min(end);
            let me = self.clone();
            handles.push(tokio::spawn(async move {
                me.fetch_range_bytes(s, e, gen).await
            }));
        }
        let mut out: Vec<u8> = Vec::with_capacity(len as usize);
        let mut first_err: Option<FetchFailure> = None;
        for h in handles {
            match h.await {
                Ok(Ok(chunk)) => out.extend_from_slice(&chunk),
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(FetchFailure::Other(format!(
                            "parallel range task failed: {e}"
                        )));
                    }
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        if out.len() as u64 != len {
            return Err(FetchFailure::Other(format!(
                "parallel range length mismatch: expected {len}, got {}",
                out.len()
            )));
        }
        Ok(out)
    }

    async fn fetch_range_bytes(
        &self,
        start: u64,
        end: u64,
        gen: Option<u64>,
    ) -> std::result::Result<Vec<u8>, FetchFailure> {
        let expect = (end - start + 1) as usize;
        let mut attempt: usize = 0;
        let mut last_permission: Option<(u16, String)> = None;
        loop {
            // 已熔断：不再发起换链/请求
            if self.fatal.load(Ordering::Relaxed) {
                return Err(FetchFailure::Other(self.fatal_reason_text()));
            }
            if let Some(g) = gen {
                if g != self.seek_gen.load(Ordering::Relaxed) {
                    return Err(FetchFailure::Canceled("预读任务已被 seek 取消".to_string()));
                }
            }
            let (generation, link) = match self.link_snapshot().await {
                Ok(v) => v,
                Err(e) => return Err(FetchFailure::Other(e.to_string())),
            };
            match self.client.get_range(&link, start, end).await {
                Ok(raw) if raw.status == 206 => {
                    if raw.body.len() == expect {
                        return Ok(raw.body);
                    }
                }
                Ok(raw) if raw.status == 200 && raw.upstream_ignored_range => {
                    if raw.body.len() == expect {
                        return Ok(raw.body);
                    }
                }
                Ok(raw) if raw.status == 416 => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    return Err(FetchFailure::Other(format!(
                        "上游 416：请求范围 {start}-{end} 超出文件大小（本地 total={}）",
                        self.total
                    )));
                }
                Ok(raw) if raw.is_auth_expired() => {
                    last_permission = Some((raw.status, raw.error_snippet.trim().to_string()));
                }
                Ok(raw) if raw.is_transient() => {}
                Ok(raw) => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    return Err(FetchFailure::Other(format!(
                        "上游返回异常状态 {}：{}",
                        raw.status,
                        raw.error_snippet.trim()
                    )));
                }
                Err(_) => {}
            }
            if attempt >= self.cfg.max_link_restarts {
                self.errors.fetch_add(1, Ordering::Relaxed);
                if let Some((status, snippet)) = last_permission {
                    return Err(FetchFailure::Permission { status, snippet });
                }
                return Err(FetchFailure::Other(format!(
                    "上游连续失败（已换链 {attempt} 次），范围 {start}-{end} 读取放弃"
                )));
            }
            attempt += 1;
            if let Err(e) = self.refresh_link(generation).await {
                return Err(FetchFailure::Other(format!("换链失败：{e}")));
            }
        }
    }

    /// 取当前直链；若 `expire_at` 将到（45s 内）主动换链。
    async fn link_snapshot(&self) -> Result<(u64, DirectLink)> {
        let mut st = self.link.lock().await;
        if let Some(expire_at) = st.link.expire_at {
            if wp_core::util::now_ts() + LINK_EXPIRE_MARGIN_SECS >= expire_at {
                self.refresh_locked(&mut st).await?;
            }
        }
        Ok((st.generation, st.link.clone()))
    }

    /// 上游拒绝后换链；若别的并发任务已经换过（代次变化）则直接复用。
    async fn refresh_link(&self, stale_generation: u64) -> Result<()> {
        let mut st = self.link.lock().await;
        if st.generation != stale_generation {
            return Ok(());
        }
        self.refresh_locked(&mut st).await
    }

    async fn refresh_locked(&self, st: &mut LinkState) -> Result<()> {
        let new_link = self.provider.direct_link(&self.remote_path).await?;
        st.link = new_link;
        st.generation += 1;
        let n = self.restarts.fetch_add(1, Ordering::Relaxed) + 1;
        wp_core::log_info!("wp-stream", "链接热换成功（第 {n} 次）：{}", self.display);
        Ok(())
    }

    // ───────────────────────── 预读 ─────────────────────────

    fn spawn_prefetch(self: &Arc<Self>) {
        if self.cfg.readahead_bytes == 0 || self.total == 0 {
            return;
        }
        // 预读循环只持 Weak<Session>：sleep 期间不拖住 Session/CacheEntry 的 Arc，
        // 关闭会话后缓存能立即释放（否则已完成的 `.data` 会被 LRU 误判为「仍在使用中」）。
        let weak = Arc::downgrade(self);
        let handle = tokio::spawn(async move { Self::prefetch_loop(weak).await });
        if let Ok(mut slot) = self.prefetch_task.lock() {
            *slot = Some(handle);
        }
    }

    /// 停止后台预读循环（关闭会话时调用）：abort + closed 标志，立即停止调度新块。
    fn stop_prefetch(&self) {
        if let Ok(mut slot) = self.prefetch_task.lock() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
    }

    /// 后台预读：从播放位置起维护 `effective_readahead` 窗口，多连接预取缺失块。
    ///
    /// task-18：seek 时暂停（`prefetch_pause_until_ms`）、代次取消（`seek_gen`）、
    /// 弱网自动降窗（`effective_readahead`）、播放器等待中的块让路。
    ///
    /// task-29：`prefetch_all=true` 时忽略窗口上限，从当前块起环形覆盖全部缺失块
    /// （先当前位置及之后，再回头补 seek 之前的块）直到 `cache.is_complete()`；
    /// `Failed`（瞬时上游失败 / 被 seek 取消）块按指数退避重试，不再永久跳过；
    /// 优先块仅在请求活跃期间让路（请求结束即由 [`PriorityGuard`] 释放，超时仅作兜底）。
    /// 关闭 / 熔断 / seek 暂停语义保持不变。
    async fn prefetch_loop(weak: Weak<Self>) {
        let Some(initial) = weak.upgrade() else {
            return;
        };
        let sem = Arc::new(Semaphore::new(initial.cfg.parallel_fetches.max(1)));
        drop(initial);
        loop {
            let Some(me) = weak.upgrade() else {
                return;
            };
            // 本 tick 结束后的等待（毫秒）：0 = 本轮确实 spawn 了新任务，让出后立即下一轮。
            let wait_ms: u64;
            {
                if me.closed.load(Ordering::Relaxed) || me.fatal.load(Ordering::Relaxed) {
                    return;
                }
                let now_ms = me.started.elapsed().as_millis() as u64;
                if now_ms < me.prefetch_pause_until_ms.load(Ordering::Relaxed) {
                    wait_ms = PREFETCH_TICK.as_millis() as u64;
                } else {
                    // prefetch_all：失败重试按指数退避（最多睡一个 tick，以便及时响应关闭/seek）。
                    let backoff_until = if me.cfg.prefetch_all {
                        me.prefetch_backoff_until_ms.load(Ordering::Relaxed)
                    } else {
                        0
                    };
                    let window = me.effective_readahead.load(Ordering::Relaxed);
                    if now_ms < backoff_until {
                        wait_ms =
                            (backoff_until - now_ms).clamp(1, PREFETCH_TICK.as_millis() as u64);
                    } else if me.cache.is_complete() {
                        return;
                    } else if !me.cfg.prefetch_all && window == 0 {
                        // 旧窗口语义：readahead=0（含弱网降级到 0）= 暂停预读。
                        // prefetch_all 只受 spawn_prefetch 的 readahead_bytes==0 总开关约束。
                        wait_ms = PREFETCH_TICK.as_millis() as u64;
                    } else {
                        let gen = me.seek_gen.load(Ordering::Relaxed);
                        let pos = me
                            .position
                            .load(Ordering::Relaxed)
                            .min(me.total.saturating_sub(1));
                        let chunk_bytes = me.cache.chunk_bytes().max(1);
                        let n_chunks = me.cache.chunk_count();
                        let first = (pos / chunk_bytes).min(n_chunks.saturating_sub(1));
                        let priority = me.priority_chunk.load(Ordering::Relaxed);
                        // 播放器优先块在请求仍活跃期间让路（请求结束由 PriorityGuard 清除）；
                        // 这里的超时只是极端兜底（客户端一直不读导致 handler 永久阻塞），
                        // 避免该块被永久留在跳过集里导致永远不 complete。
                        // 正常等待中该块是 Loading，下面的状态判断本来也不会重复下载。
                        let priority_fresh = priority != u64::MAX
                            && now_ms.saturating_sub(
                                me.priority_since_ms.load(Ordering::Relaxed),
                            ) < PRIORITY_HOLD_MS;
                        // 本轮扫描序列：prefetch_all = 从当前块起环形全部块；否则 = 旧 readahead 窗口。
                        // 用 (start, len) 迭代而非分配 Vec，避免大文件（最多 65536 块）每 tick 堆分配。
                        let (scan_start, scan_len) = if me.cfg.prefetch_all {
                            (first, n_chunks)
                        } else {
                            let window_end = pos.saturating_add(window).min(me.total);
                            let last = (window_end.saturating_sub(1) / chunk_bytes)
                                .min(n_chunks.saturating_sub(1));
                            (first, last.saturating_sub(first).saturating_add(1))
                        };
                        let mut spawned = 0usize;
                        for off in 0..scan_len {
                            let idx = if me.cfg.prefetch_all {
                                (scan_start + off) % n_chunks.max(1)
                            } else {
                                scan_start + off
                            };
                            if idx == priority && (!me.cfg.prefetch_all || priority_fresh) {
                                // 播放器请求路径会优先下载该块，预读不抢
                                continue;
                            }
                            let retriable = match me.cache.chunk_state(idx) {
                                ChunkState::Ready | ChunkState::Loading => false,
                                ChunkState::Missing => true,
                                // 旧窗口语义保持跳过 Failed；prefetch_all 要「最终全缓存」，
                                // 失败或被 seek 取消（Failed）的块必须退避重试。
                                ChunkState::Failed(_) => me.cfg.prefetch_all,
                            };
                            if !retriable {
                                continue;
                            }
                            let Ok(permit) = sem.clone().try_acquire_owned() else {
                                break;
                            };
                            spawned += 1;
                            let task_session = me.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                // 预读代次取消：seek 后旧任务不再下载
                                if task_session.seek_gen.load(Ordering::Relaxed) != gen {
                                    return;
                                }
                                match task_session.ensure_chunk_gen(idx, Some(gen)).await {
                                    Ok(()) => {
                                        if task_session.cfg.prefetch_all {
                                            // 有块成功 → 清零连续失败计数并解除退避。
                                            task_session
                                                .prefetch_failures
                                                .store(0, Ordering::Relaxed);
                                            task_session
                                                .prefetch_backoff_until_ms
                                                .store(0, Ordering::Relaxed);
                                        }
                                    }
                                    Err(e) => {
                                        // seek 取消不算上游失败（不拖慢 seek 后补块）；
                                        // 真实失败才累计并按指数退避，避免上游持续失败时刷请求。
                                        if task_session.cfg.prefetch_all && !e.is_canceled() {
                                            let n = task_session
                                                .prefetch_failures
                                                .fetch_add(1, Ordering::Relaxed)
                                                + 1;
                                            let delay = prefetch_retry_delay_ms(n);
                                            let now = task_session.started.elapsed().as_millis()
                                                as u64;
                                            task_session.prefetch_backoff_until_ms.fetch_max(
                                                now.saturating_add(delay),
                                                Ordering::Relaxed,
                                            );
                                        }
                                    }
                                }
                            });
                        }
                        wait_ms = if spawned == 0 {
                            PREFETCH_TICK.as_millis() as u64
                        } else {
                            0
                        };
                    }
                }
            }
            // 进入等待前释放本轮 Arc：sleep 期间不拖住 Session/CacheEntry，
            // 关闭会话后缓存可立即释放（在途下载任务仍各自持有 Arc，直至收尾）。
            drop(me);
            if wait_ms > 0 {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            } else {
                // 让刚 spawn 的预读任务先跑（同块去重/状态推进），也避免紧凑空转。
                tokio::task::yield_now().await;
            }
        }
    }
}

/// prefetch_all 预读失败退避：200ms 起指数增长，封顶 3s。
fn prefetch_retry_delay_ms(consecutive_failures: u64) -> u64 {
    let shift = consecutive_failures.saturating_sub(1).min(5);
    (PREFETCH_RETRY_BASE_MS << shift).min(PREFETCH_RETRY_MAX_MS)
}

async fn write_416(stream: &mut TcpStream, total: u64, keep_alive: bool) -> io::Result<()> {
    let headers = vec![
        (
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        ),
        (
            "Content-Range".to_string(),
            range::content_range_star(total),
        ),
        ("Content-Length".to_string(), "0".to_string()),
    ];
    write_head(stream, 416, "Range Not Satisfiable", &headers, !keep_alive).await
}

/// 按扩展名猜 Content-Type（播放器主要靠它选解复用器）。
fn content_type_for(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" | "f4v" => "video/mp4",
        "mkv" | "mk3d" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "flv" => "video/x-flv",
        "wmv" | "asf" => "video/x-ms-wmv",
        "mpg" | "mpeg" => "video/mpeg",
        "iso" => "application/octet-stream",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" | "aac" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "srt" => "application/x-subrip",
        "ass" | "ssa" => "text/x-ssa",
        "sup" => "application/octet-stream",
        "zip" | "7z" | "rar" | "tar" | "gz" | "bin" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types() {
        assert_eq!(content_type_for("/a/b/c.mp4"), "video/mp4");
        assert_eq!(content_type_for("movie.MKV"), "video/x-matroska");
        assert_eq!(content_type_for("noext"), "application/octet-stream");
        assert_eq!(content_type_for("字幕.ass"), "text/x-ssa");
    }

    #[test]
    fn effective_config_clamps() {
        let cfg = StreamConfig {
            chunk_bytes: 0,
            parallel_fetches: 0,
            ..Default::default()
        };
        let e = EffectiveConfig::from(&cfg);
        assert_eq!(e.chunk_bytes, 1);
        assert_eq!(e.parallel_fetches, 1);
        assert!(e.prefetch_all, "默认保持 prefetch_all=true");
    }

    #[test]
    fn prefetch_retry_backoff_grows_and_is_bounded() {
        assert_eq!(prefetch_retry_delay_ms(0), PREFETCH_RETRY_BASE_MS);
        assert_eq!(prefetch_retry_delay_ms(1), 200);
        assert_eq!(prefetch_retry_delay_ms(2), 400);
        assert_eq!(prefetch_retry_delay_ms(3), 800);
        assert_eq!(prefetch_retry_delay_ms(4), 1600);
        assert_eq!(prefetch_retry_delay_ms(5), 3000);
        assert_eq!(prefetch_retry_delay_ms(6), PREFETCH_RETRY_MAX_MS);
        assert_eq!(prefetch_retry_delay_ms(1000), PREFETCH_RETRY_MAX_MS);
    }

    #[test]
    fn keep_alive_defaults() {
        let mut r = HttpRequest {
            version: "HTTP/1.1".into(),
            ..Default::default()
        };
        assert!(r.keep_alive());
        r.headers.insert("connection".into(), "close".into());
        assert!(!r.keep_alive());
        let mut r10 = HttpRequest {
            version: "HTTP/1.0".into(),
            ..Default::default()
        };
        assert!(!r10.keep_alive());
        r10.headers.insert("connection".into(), "keep-alive".into());
        assert!(r10.keep_alive());
    }
}
