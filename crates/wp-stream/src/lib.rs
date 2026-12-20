//! 网盘流代理：把 `DirectLink`（url + headers）包装成本地 HTTP 地址，
//! 并提供磁盘预读缓存、链接过期热换、Range 透传，为播放器隔离网络抖动。
//!
//! 任务 T12–T14 实现：
//! * [`StreamProxy::start`]：启动本地 tokio HTTP 服务（`127.0.0.1:0` + `/s/<token>`）；
//! * [`StreamProxy::open`]：取 `Drive::direct_link` → 建缓存 → 返回可播 URL；
//! * [`StreamProxy::stats`] / [`StreamProxy::close`]：缓冲/吞吐/换链统计与关闭；
//! * [`probe_range`]：M0-E1 真机 Range 能力探测（CLI `probe-range`）。
//!
//! 典型用法：
//! ```no_run
//! # async fn demo(drive: std::sync::Arc<dyn wp_drive::Drive>) -> wp_core::Result<()> {
//! use wp_stream::{StreamConfig, StreamProxy};
//! let proxy = StreamProxy::new(StreamConfig::default());
//! let handle = proxy.open(drive, "/电影/示例.mp4").await?;
//! println!("播放地址：{}", handle.url); // 交给 libmpv / VLC
//! println!("{:?}", proxy.stats(&handle.token));
//! proxy.close(&handle.token);
//! # Ok(()) }
//! ```
//!
//! 实现分层：
//! * [`range`]：HTTP Range 解析（单段）；
//! * `cache`：磁盘分块缓存 + 同块去重 + LRU；
//! * `upstream`：直链注入头、200/206 处理、错误分类；
//! * `proxy`：本地 HTTP 服务、预读、换链；
//! * `probe`：Range 能力探测。

mod cache;
pub mod playback;
mod probe;
mod proxy;
pub mod range;
mod upstream;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use wp_core::model::DirectLink;
use wp_core::{Error, Result};
use wp_drive::Drive;

pub use cache::{cache_key, CacheConfig, CacheEntry, CacheManager, ChunkState};
pub use playback::{resolve_playback, resolve_playback_with_provider, PlaybackSource};
pub use probe::{probe_range, probe_with_provider, ProbeStep, RangeProbe};
pub use upstream::{
    DriveLinkProvider, LinkProvider, RawResponse, TransportError, UpstreamClient, UpstreamConfig,
};

/// 代理配置。
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// 缓存目录（建议 `数据/播放器/缓存/stream`；空 = 系统临时目录）。
    pub cache_dir: PathBuf,
    /// 预读窗口（字节，按码率自适应前先用固定值）。
    /// 0 = 关闭后台预读的**总开关**（即使 `prefetch_all=true` 也不启动后台预读）。
    pub readahead_bytes: u64,
    /// 缓存上限（LRU 淘汰），0 = 不限制。
    pub max_cache_bytes: u64,
    /// 分块大小。
    pub chunk_bytes: u64,
    /// 并行预取连接数（上游支持 Range 时）。
    pub parallel_fetches: usize,
    /// 单块最多换链重试次数（T14：默认 3）。
    pub max_link_restarts: usize,
    /// 单次上游请求读超时（秒）。
    pub request_timeout_secs: u64,
    /// 上游建连超时（秒）。
    pub connect_timeout_secs: u64,
    /// 弱网自适应分块/首字节（task-18，默认开）：
    /// 冷读**先回响应头**，再用 `startup_first_bytes` 小块直发首字节（不必等整个 4MB 块），
    /// 之后按 `chunk_bytes` 稳定分块；实测带宽低于 `adaptive_weak_mbps` 时自动降级预读窗口。
    /// `false` = 旧语义（首块就绪才回响应头）。
    pub adaptive_chunk: bool,
    /// 首字节引导块大小（默认 1MB；0 = 关闭引导，等价旧行为）。
    pub startup_first_bytes: u64,
    /// seek 优先（默认开）：客户端跳转时暂停后台预读，把带宽让给 seek 目标块。
    pub seek_priority: bool,
    /// seek 后暂停后台预读的时长（毫秒，默认 400；弱网自动 ×2）。
    pub seek_pause_ms: u64,
    /// 观测带宽低于该值（Mbps）判为弱网（默认 20.0）。
    pub adaptive_weak_mbps: f64,
    /// 弱网时本会话预读窗口上限（默认 32MB；仅 `prefetch_all=false` 的旧窗口语义生效）。
    /// `prefetch_all=true` 时弱网仍会记录/降级统计，但不再限制全文件缓存（否则极慢链路永远缓存不完）。
    pub weak_readahead_bytes: u64,
    /// 播放时默认持续缓存直到整个文件完成（task-29 用户要求）。
    ///
    /// `true`（默认）：后台预读不只限当前 `readahead_bytes` 窗口，而是从播放位置起环形覆盖
    /// **所有**缺失块（先当前位置及之后，再回头补 seek 之前未缓存的块），直到
    /// `cache.is_complete()`；瞬时失败 / 被 seek 取消的块会指数退避重试，不会永久跳过。
    /// 仍受以下原规则约束：`readahead_bytes == 0`（显式关闭后台预读，不启动）、seek 暂停与
    /// 代次取消、权限类 4xx 熔断、会话关闭；弱网降级窗口不再限制全文件缓存。
    /// 对百度非会员等极慢链路，播放期间会一直缓存；缓存完整后可直接本地播放。
    ///
    /// `false`：保留旧语义，只预取 `effective_readahead` 窗口内的块（弱网自动降窗）。
    pub prefetch_all: bool,
    /// 上游权限类 4xx 连续失败熔断阈值（默认 2；0 = 关闭熔断）。
    ///
    /// 同一会话连续 N 个分块因 401/403/410（权限/链接失效类）失败 → 会话 `fatal`：
    /// 停止预读、不再换链，后续 GET 直接 502 + 可读原因，治理「永久 403 重试风暴」
    /// （超时/网络类错误不计入，仍走 normal 换链重试）。
    pub failure_breaker_threshold: usize,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            cache_dir: PathBuf::new(),
            // 4K（40–100Mbps）预读 ≈8.5–25s 缓冲；弱网/移动端建议手动降到 32–64MB
            // （见 docs/PLAYER_PERF.md §4，预读过大会与 seek 抢带宽，自适应优化见 task-18）。
            readahead_bytes: 128 * 1024 * 1024,
            max_cache_bytes: 20 * 1024 * 1024 * 1024,
            chunk_bytes: 4 * 1024 * 1024,
            // 多连接预取聚合 2–5×（PLAYER_PERF 实测 parallel=2 聚合 ≈21.8Mbps）
            parallel_fetches: 4,
            max_link_restarts: 3,
            request_timeout_secs: 30,
            connect_timeout_secs: 10,
            // task-18 弱网自适应：首字节 1MB 小块先流式回给播放器，再按 4MB 稳定分块；
            // 弱网（<20Mbps）自动把预读窗口降到 32MB，减少与 seek 抢带宽。
            adaptive_chunk: true,
            startup_first_bytes: 1024 * 1024,
            seek_priority: true,
            seek_pause_ms: 400,
            adaptive_weak_mbps: 20.0,
            weak_readahead_bytes: 32 * 1024 * 1024,
            prefetch_all: true,
            failure_breaker_threshold: 2,
        }
    }
}

/// 打开后的流句柄（交给播放器）。
#[derive(Debug, Clone)]
pub struct StreamHandle {
    /// 播放地址：普通文件是本地 URL `http://127.0.0.1:<port>/s/<token>`；
    /// HLS 直连时是原始 m3u8 URL（此时 `direct == true`、`token` 为空）。
    pub url: String,
    pub token: String,
    pub display: String,
    pub total_bytes: u64,
    /// 是否「直连播放」而非本地代理（HLS/m3u8 流专用）：
    /// `true` 时播放器应直接 `loadfile url` 并把 `headers` 注入其 HTTP 请求
    /// （mpv `--http-header-fields`）；此时 [`StreamProxy::stats`] 返回 `None`（无代理会话）。
    pub direct: bool,
    /// 直连播放需要注入的 HTTP 头（HLS 常见是 Cookie/Referer/UA）；普通代理流为空。
    pub headers: Vec<(String, String)>,
}

/// 流统计（UI 缓冲条/诊断面板）。
#[derive(Debug, Clone, Default)]
pub struct StreamStats {
    /// 已缓存字节数。
    pub buffered_bytes: u64,
    pub total_bytes: u64,
    /// 累计从上游下载字节。
    pub downloaded_bytes: u64,
    /// 平均下载码率（bit/s）。
    pub bitrate_bps: f64,
    /// 链接热换次数。
    pub upstream_restarts: u64,
    /// 错误次数。
    pub errors: u64,
    /// 是否整个文件都已缓存。
    pub complete: bool,
    /// 是否观测到弱网（首字节引导实测带宽低于阈值，task-18）。
    pub weak_network: bool,
    /// 本会话实际预读窗口（弱网会降级，task-18）。
    pub effective_readahead_bytes: u64,
    /// seek 触发后台预读暂停的次数（task-18 诊断）。
    pub seek_pauses: u64,
    /// 首字节引导累计发送字节（task-18 诊断）。
    pub bootstrap_bytes: u64,
    /// 最近一次首字节引导实测带宽（Mbps）。
    pub bootstrap_mbps: f64,
    /// 是否已熔断（上游权限类 4xx 连续失败，task-21）。
    pub fatal: bool,
    /// 熔断原因（可读，GUI 直接显示；未熔断为空串）。
    pub fatal_reason: String,
    /// 当前连续失败的块数（成功块会清零；熔断阈值为 `failure_breaker_threshold`）。
    pub consecutive_failures: u64,
}

/// 当前代理会话的磁盘缓存快照（供 AI 字幕等后台任务复用已下载块，不再重复走网络）。
#[derive(Debug, Clone)]
pub struct CacheSnapshot {
    /// 稀疏数据文件：完整文件布局，已完成的块写入对应偏移。
    pub data_path: PathBuf,
    pub total: u64,
    pub chunk_bytes: u64,
    /// 下标 = 块号；true = 已完整落盘可用。
    pub ready: Vec<bool>,
}

/// 本地流代理。
pub struct StreamProxy {
    config: StreamConfig,
    inner: tokio::sync::OnceCell<Arc<proxy::ProxyInner>>,
}

impl StreamProxy {
    pub fn new(config: StreamConfig) -> Self {
        Self {
            config,
            inner: tokio::sync::OnceCell::new(),
        }
    }

    pub fn config(&self) -> &StreamConfig {
        &self.config
    }

    /// 修改配置（只能在 [`start`](Self::start) 之前生效；已启动时返回错误）。
    pub fn set_config(&mut self, config: StreamConfig) -> Result<()> {
        if self.inner.initialized() {
            return Err(Error::other("流代理已启动，不能再修改配置"));
        }
        self.config = config;
        Ok(())
    }

    /// 启动代理（幂等；绑定 `127.0.0.1:0`，返回实际端口）。
    pub async fn start(&self) -> Result<u16> {
        Ok(self.ensure_started().await?.port())
    }

    /// 当前已绑定端口（未启动返回 None）。
    pub fn port(&self) -> Option<u16> {
        self.inner.get().map(|inner| inner.port())
    }

    async fn ensure_started(&self) -> Result<Arc<proxy::ProxyInner>> {
        self.inner
            .get_or_try_init(|| async { proxy::ProxyInner::start(&self.config).await })
            .await
            .cloned()
    }

    /// 为指定网盘文件打开流（内部取 DirectLink、启动预读）。
    pub async fn open(&self, drive: Arc<dyn Drive>, remote_path: &str) -> Result<StreamHandle> {
        let provider: Arc<dyn LinkProvider> = Arc::new(DriveLinkProvider::new(drive));
        self.open_with_provider(provider, remote_path).await
    }

    /// 同 [`open`](Self::open)，但直接接受 [`LinkProvider`]（单测/自定义取链用）。
    pub async fn open_with_provider(
        &self,
        provider: Arc<dyn LinkProvider>,
        remote_path: &str,
    ) -> Result<StreamHandle> {
        let inner = self.ensure_started().await?;
        inner.open(provider, remote_path).await
    }

    /// 用**已取到的直链**打开代理流（不再重复请求 `direct_link`）。
    ///
    /// 供 [`resolve_playback`] / GUI 在「一次取链 → 判断是否 HLS → 非 HLS 建代理」链路里复用，
    /// 避免同一路径取两次直链（很多网盘 `direct_link` 有额外耗时/配额）。
    /// `provider` 仍用于后续链接过期热换（401/403/410/expire_at）。
    pub async fn open_with_link(
        &self,
        drive: Arc<dyn Drive>,
        remote_path: &str,
        link: DirectLink,
    ) -> Result<StreamHandle> {
        let provider: Arc<dyn LinkProvider> = Arc::new(DriveLinkProvider::new(drive));
        self.open_link_with_provider(provider, remote_path, link)
            .await
    }

    /// 同 [`open_with_link`](Self::open_with_link)，但接受 [`LinkProvider`]（单测/自定义取链用）。
    pub async fn open_link_with_provider(
        &self,
        provider: Arc<dyn LinkProvider>,
        remote_path: &str,
        link: DirectLink,
    ) -> Result<StreamHandle> {
        let inner = self.ensure_started().await?;
        inner.open_with_link(provider, remote_path, link).await
    }

    /// 取流统计（未打开的 token 返回 None）。
    pub fn stats(&self, token: &str) -> Option<StreamStats> {
        self.inner.get().and_then(|inner| inner.stats(token))
    }

    /// 读取某个播放会话的缓存块就绪情况（AI 字幕在线音频抽取用）。
    pub fn cache_snapshot(&self, token: &str) -> Option<CacheSnapshot> {
        let inner = self.inner.get()?;
        inner.cache_snapshot(token)
    }

    /// 固定一个缓存数据文件（通常是整文件缓存完成、切本地播放用的 `.data`）：
    /// 固定期间 LRU 容量清理不会删除它。停止本地播放/切换文件时调用 [`unpin_cache`](Self::unpin_cache)。
    ///
    /// 说明：整文件缓存完成后调用 [`close`](Self::close) 会自动把该缓存设为「最近完成」自动 pin
    /// （只保留最近一个，下一个完整缓存关闭时自动让位），因此即使调用方不显式 pin，
    /// 「完成 → close → 本地播放」的 `.data` 也不会在容量未超限时被下一次 open 清掉。
    /// 返回该路径当前是否被缓存管理器跟踪。
    pub fn pin_cache(&self, data_path: &Path) -> bool {
        self.inner
            .get()
            .map(|inner| inner.pin_cache(data_path))
            .unwrap_or(false)
    }

    /// 解除 [`pin_cache`](Self::pin_cache) 的固定（同时清除匹配的「最近完成」自动 pin）。
    /// 若此时总占用已超 `max_cache_bytes`，会立即做一次 LRU 清理，可能删除该数据文件。
    /// 返回该路径之前是否处于固定状态。
    pub fn unpin_cache(&self, data_path: &Path) -> bool {
        self.inner
            .get()
            .map(|inner| inner.unpin_cache(data_path))
            .unwrap_or(false)
    }

    /// 该缓存数据文件当前是否受保护（显式 [`pin_cache`](Self::pin_cache) 或「最近完成」自动 pin）。
    pub fn is_cache_pinned(&self, data_path: &Path) -> bool {
        self.inner
            .get()
            .map(|inner| inner.is_cache_pinned(data_path))
            .unwrap_or(false)
    }

    /// 关闭流（停止预读、释放缓存项引用；缓存文件保留给下次命中）。
    ///
    /// 若关闭时整个文件已缓存完成，该缓存会被自动固定为「最近完成」缓存
    /// （保护「完成 → close → 本地播放 `.data`」窗口；见 [`pin_cache`](Self::pin_cache)）。
    pub fn close(&self, token: &str) {
        if let Some(inner) = self.inner.get() {
            inner.close(token);
        }
    }

    /// 当前打开中的流数量。
    pub fn session_count(&self) -> usize {
        self.inner
            .get()
            .map(|inner| inner.session_count())
            .unwrap_or(0)
    }

    /// 停止代理服务（关闭全部会话并跳出 accept 循环）。
    pub async fn shutdown(&self) {
        if let Some(inner) = self.inner.get() {
            inner.shutdown().await;
        }
    }
}

impl Drop for StreamProxy {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.get() {
            inner.close_all_sync();
        }
    }
}
