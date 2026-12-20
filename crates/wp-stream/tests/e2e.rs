//! wp-stream 端到端测试：本地 mock 上游（tokio TcpListener 实现 Range 服务）+ mock LinkProvider。
//!
//! 覆盖：
//! * HTTP 语义：GET/HEAD、单段 Range、开区间、suffix、多段 400、416、未知 token 404、keep-alive；
//! * 缓存：同范围第二次请求不再打上游、跨块 Range、后台预读；
//! * 换链：上游 403 → 重新 direct_link → 续传成功；换链次数耗尽 → 502；expire_at 到期主动换链；
//! * 上游忽略 Range（200）→ 整文件回退裁剪；
//! * 探测：probe_with_provider 对 206 / 200 两种上游的结论。
//!
//! 说明：不联网、不碰真实网盘；缓存目录全部在系统临时目录并在测试结束删除。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use wp_core::model::DirectLink;
use wp_stream::range;
use wp_stream::{probe_with_provider, LinkProvider, StreamConfig, StreamProxy};

// ───────────────────────── 测试临时目录 ─────────────────────────

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("wp-stream-e2e-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("创建测试临时目录");
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ───────────────────────── mock 上游 ─────────────────────────

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    #[allow(dead_code)]
    path: String,
    headers: HashMap<String, String>,
}

#[derive(Default)]
struct MockState {
    /// 固定返回的状态码（非空时优先于正常处理），用于制造 403/500。
    forced_status: Mutex<Option<u16>>,
    /// 接下来 N 个请求返回 500（模拟瞬时网络/上游失败），用于验证预读失败重试。
    transient_failures: AtomicUsize,
    /// 记录收到的请求。
    requests: Mutex<Vec<RecordedRequest>>,
}

impl MockState {
    fn hits(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    fn set_forced_status(&self, status: Option<u16>) {
        *self.forced_status.lock().unwrap() = status;
    }
    fn fail_next(&self, n: usize) {
        self.transient_failures.store(n, Ordering::SeqCst);
    }
    /// 若还有待消费的瞬时失败次数则消费一次并返回 true。
    fn take_transient_failure(&self) -> bool {
        let mut cur = self.transient_failures.load(Ordering::SeqCst);
        while cur > 0 {
            match self.transient_failures.compare_exchange(
                cur,
                cur - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
        false
    }
    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

struct MockUpstream {
    url: String,
    state: Arc<MockState>,
    task: tokio::task::JoinHandle<()>,
}

impl MockUpstream {
    async fn start(body: Vec<u8>, supports_range: bool) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(MockState::default());
        let body = Arc::new(body);
        let st = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let st = st.clone();
                let body = body.clone();
                tokio::spawn(async move {
                    serve_mock_conn(stream, st, body, supports_range).await;
                });
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/file"),
            state,
            task,
        }
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_mock_conn(
    mut stream: TcpStream,
    state: Arc<MockState>,
    body: Arc<Vec<u8>>,
    supports_range: bool,
) {
    let Some(req) = read_mock_request(&mut stream).await else {
        return;
    };
    state.requests.lock().unwrap().push(req.clone());
    let mut forced = *state.forced_status.lock().unwrap();
    if forced.is_none() && state.take_transient_failure() {
        forced = Some(500);
    }
    if let Some(code) = forced {
        let reason = match code {
            403 => "Forbidden",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "Error",
        };
        let resp =
            format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }

    let mut extra_headers = String::new();
    let mut body_bytes: Vec<u8> = Vec::new();
    let mut status = 200u16;
    let mut reason = "OK";
    let mut content_range: Option<String> = None;
    let is_head = req.method == "HEAD";
    if is_head {
        if supports_range {
            extra_headers.push_str("Accept-Ranges: bytes\r\n");
        }
    } else {
        let mut served = false;
        if let Some(value) = req.headers.get("range").cloned() {
            if supports_range {
                if let Ok(spec) = range::parse_range_header(&value) {
                    if let Ok((start, end)) = range::resolve_range(spec, body.len() as u64) {
                        status = 206;
                        reason = "Partial Content";
                        content_range = Some(range::content_range(start, end, body.len() as u64));
                        body_bytes = body[start as usize..=end as usize].to_vec();
                        extra_headers.push_str("Accept-Ranges: bytes\r\n");
                        served = true;
                    }
                }
            }
        }
        if !served {
            body_bytes = body.as_ref().clone();
            if supports_range {
                extra_headers.push_str("Accept-Ranges: bytes\r\n");
            }
        }
    }
    let content_length = if is_head {
        body.len()
    } else {
        body_bytes.len()
    };
    let mut resp = format!("HTTP/1.1 {status} {reason}\r\n{extra_headers}");
    resp.push_str("Content-Type: video/mp4\r\n");
    if let Some(cr) = content_range {
        resp.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    resp.push_str(&format!(
        "Content-Length: {content_length}\r\nConnection: close\r\n\r\n"
    ));
    let _ = stream.write_all(resp.as_bytes()).await;
    if !body_bytes.is_empty() {
        let _ = stream.write_all(&body_bytes).await;
    }
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// 从 mock 上游连接读取一个完整请求（到 `\r\n\r\n` 为止）。
async fn read_mock_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 64 * 1024 {
            return None;
        }
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let mut lines = head.split("\r\n");
            let req_line = lines.next()?;
            let mut parts = req_line.split_whitespace();
            let method = parts.next()?.to_string();
            let path = parts.next().unwrap_or("/").to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            return Some(RecordedRequest {
                method,
                path,
                headers,
            });
        }
    }
}

// ───────────────────────── mock LinkProvider ─────────────────────────

struct MockProvider {
    /// 依次返回的 url（队列尾重复使用）。
    urls: Mutex<Vec<String>>,
    size: u64,
    expire_at: Mutex<Option<i64>>,
    calls: AtomicUsize,
}

impl MockProvider {
    fn new(url: String, size: u64) -> Arc<Self> {
        Arc::new(Self {
            urls: Mutex::new(vec![url]),
            size,
            expire_at: Mutex::new(None),
            calls: AtomicUsize::new(0),
        })
    }
    fn with_urls(urls: Vec<String>, size: u64) -> Arc<Self> {
        Arc::new(Self {
            urls: Mutex::new(urls),
            size,
            expire_at: Mutex::new(None),
            calls: AtomicUsize::new(0),
        })
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
    fn set_expire_at(&self, ts: Option<i64>) {
        *self.expire_at.lock().unwrap() = ts;
    }
}

#[async_trait::async_trait]
impl LinkProvider for MockProvider {
    fn cache_key(&self) -> String {
        "mock:test".to_string()
    }
    async fn direct_link(&self, _remote_path: &str) -> wp_core::Result<DirectLink> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let url = {
            let urls = self.urls.lock().unwrap();
            urls.get(n)
                .or_else(|| urls.last())
                .cloned()
                .unwrap_or_default()
        };
        Ok(DirectLink {
            url,
            headers: vec![
                ("X-Mock-Auth".to_string(), "secret".to_string()),
                ("Referer".to_string(), "https://mock/".to_string()),
            ],
            expire_at: *self.expire_at.lock().unwrap(),
            size: self.size,
            file_name: "sample.mp4".to_string(),
            is_hls: false,
        })
    }
}

// ───────────────────────── 工具 ─────────────────────────

fn body_of(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn test_config(cache_dir: &Path, chunk: u64, readahead: u64) -> StreamConfig {
    StreamConfig {
        cache_dir: cache_dir.to_path_buf(),
        readahead_bytes: readahead,
        max_cache_bytes: 256 * 1024 * 1024,
        chunk_bytes: chunk,
        parallel_fetches: 2,
        max_link_restarts: 3,
        request_timeout_secs: 5,
        connect_timeout_secs: 3,
        // 现有用例保持旧语义（首块就绪才回头），自适应/seek 优先由 task-18 新用例单独开关
        adaptive_chunk: false,
        startup_first_bytes: 0,
        seek_priority: false,
        seek_pause_ms: 400,
        adaptive_weak_mbps: 20.0,
        weak_readahead_bytes: 32 * 1024 * 1024,
        prefetch_all: false,
        failure_breaker_threshold: 2,
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap()
}

async fn cleanup(proxy: &StreamProxy) {
    proxy.shutdown().await;
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

// ───────────────────────── HTTP 语义测试 ─────────────────────────

#[tokio::test]
async fn full_get_returns_200_and_whole_body() {
    let tmp = TempDir::new("full");
    let data = body_of(300_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 64 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    assert_eq!(handle.total_bytes, data.len() as u64);

    let resp = client().get(&handle.url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["accept-ranges"], "bytes");
    assert_eq!(
        resp.headers()["content-length"],
        data.len().to_string().as_str()
    );
    let got = resp.bytes().await.unwrap();
    assert_eq!(got.as_ref(), data.as_slice());
    cleanup(&proxy).await;
}

#[tokio::test]
async fn range_get_returns_206_with_slice() {
    let tmp = TempDir::new("range");
    let data = body_of(100_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 64 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=1000-1999")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.headers()["content-range"],
        format!("bytes 1000-1999/{}", data.len()).as_str()
    );
    let got = resp.bytes().await.unwrap();
    assert_eq!(got.as_ref(), &data[1000..=1999]);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn open_ended_and_suffix_ranges() {
    let tmp = TempDir::new("ranges2");
    let data = body_of(10_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 4096, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=9990-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    let got = resp.bytes().await.unwrap();
    assert_eq!(got.as_ref(), &data[9990..]);

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=-100")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.headers()["content-range"],
        format!(
            "bytes {}-{}/{}",
            data.len() - 100,
            data.len() - 1,
            data.len()
        )
        .as_str()
    );
    let got = resp.bytes().await.unwrap();
    assert_eq!(got.as_ref(), &data[data.len() - 100..]);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn head_returns_metadata_without_body() {
    let tmp = TempDir::new("head");
    let data = body_of(50_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 16 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client().head(&handle.url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["accept-ranges"], "bytes");
    assert_eq!(
        resp.headers()["content-length"],
        data.len().to_string().as_str()
    );
    let got = resp.bytes().await.unwrap();
    assert!(got.is_empty());
    cleanup(&proxy).await;
}

#[tokio::test]
async fn multi_range_is_rejected_with_400() {
    let tmp = TempDir::new("multi");
    let data = body_of(10_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 4096, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-1,5-6")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn unsatisfiable_range_returns_416() {
    let tmp = TempDir::new("416");
    let data = body_of(10_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 4096, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=999999-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 416);
    assert_eq!(
        resp.headers()["content-range"],
        format!("bytes */{}", data.len()).as_str()
    );
    cleanup(&proxy).await;
}

#[tokio::test]
async fn unknown_token_returns_404_and_other_paths_404() {
    let tmp = TempDir::new("404");
    let data = body_of(1000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 4096, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    let port = proxy.port().unwrap();

    let resp = client()
        .get(format!("http://127.0.0.1:{port}/s/deadbeef"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    let resp = client()
        .get(format!("http://127.0.0.1:{port}/not-a-stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    let resp = client().head(&handle.url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    cleanup(&proxy).await;
}

// ───────────────────────── 缓存测试 ─────────────────────────

#[tokio::test]
async fn cache_hit_avoids_second_upstream_fetch() {
    let tmp = TempDir::new("cachehit");
    let data = body_of(200_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 64 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-999")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    let _ = resp.bytes().await.unwrap();
    let hits_after_first = mock.state.hits();
    assert_eq!(hits_after_first, 1, "首块应只请求上游一次");

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-999")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(
        mock.state.hits(),
        hits_after_first,
        "缓存命中不应再请求上游"
    );

    let stats = proxy.stats(&handle.token).unwrap();
    assert!(stats.downloaded_bytes >= 64 * 1024);
    assert!(stats.buffered_bytes >= 64 * 1024);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn cross_chunk_range_is_stitched_correctly() {
    let tmp = TempDir::new("cross");
    let data = body_of(200_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 64 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=60000-70000")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    let got = resp.bytes().await.unwrap();
    assert_eq!(got.as_ref(), &data[60000..=70000]);
    assert_eq!(mock.state.hits(), 2, "跨两块应触发两次上游请求");
    cleanup(&proxy).await;
}

#[tokio::test]
async fn upstream_headers_are_injected() {
    let tmp = TempDir::new("inject");
    let data = body_of(50_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 32 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    let requests = mock.state.requests();
    assert!(!requests.is_empty());
    let auth = requests[0].headers.get("x-mock-auth");
    assert_eq!(
        auth.map(|s| s.as_str()),
        Some("secret"),
        "直链 headers 必须注入上游请求"
    );
    let referer = requests[0].headers.get("referer");
    assert_eq!(referer.map(|s| s.as_str()), Some("https://mock/"));
    cleanup(&proxy).await;
}

#[tokio::test]
async fn prefetch_fills_readahead_window() {
    let tmp = TempDir::new("prefetch");
    let data = body_of(400_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 64 * 1024, 128 * 1024));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    let mut buffered = 0u64;
    for _ in 0..100 {
        if let Some(stats) = proxy.stats(&handle.token) {
            buffered = stats.buffered_bytes;
            if buffered >= 128 * 1024 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        buffered >= 128 * 1024,
        "后台预读应缓存预读窗口：buffered={buffered}"
    );
    cleanup(&proxy).await;
}

// ───────────────────────── 换链（T14）测试 ─────────────────────────

#[tokio::test]
async fn link_refresh_after_403_resumes_from_offset() {
    let tmp = TempDir::new("refresh");
    let data = body_of(300_000);
    let good = MockUpstream::start(data.clone(), true).await;
    let broken = MockUpstream::start(data.clone(), true).await;
    broken.state.set_forced_status(Some(403));
    // 第一次取链返回坏链（403），之后都是好链
    let provider = MockProvider::with_urls(
        vec![broken.url.clone(), good.url.clone()],
        data.len() as u64,
    );
    let proxy = StreamProxy::new(test_config(tmp.path(), 64 * 1024, 0));
    let handle = proxy
        .open_with_provider(provider.clone(), "/v.mp4")
        .await
        .unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=1000-1999")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206, "换链后应成功");
    let got = resp.bytes().await.unwrap();
    assert_eq!(got.as_ref(), &data[1000..=1999]);
    assert!(provider.calls() >= 2, "403 后应重新取直链");
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(stats.upstream_restarts >= 1, "应记录换链次数：{stats:?}");
    assert_eq!(stats.errors, 0);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn link_refresh_exhausted_returns_502() {
    let tmp = TempDir::new("exhaust");
    let data = body_of(100_000);
    let broken = MockUpstream::start(data.clone(), true).await;
    broken.state.set_forced_status(Some(403));
    let provider = MockProvider::new(broken.url.clone(), data.len() as u64);
    let mut cfg = test_config(tmp.path(), 64 * 1024, 0);
    cfg.max_link_restarts = 2;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy
        .open_with_provider(provider.clone(), "/v.mp4")
        .await
        .unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502, "换链耗尽应明确报错");
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(stats.errors >= 1);
    assert!(stats.upstream_restarts >= 2);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn expire_at_in_past_triggers_proactive_refresh() {
    let tmp = TempDir::new("expire");
    let data = body_of(80_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    provider.set_expire_at(Some(wp_core::util::now_ts() - 10)); // 一打开就已过期
    let proxy = StreamProxy::new(test_config(tmp.path(), 32 * 1024, 0));
    let handle = proxy
        .open_with_provider(provider.clone(), "/v.mp4")
        .await
        .unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert!(provider.calls() >= 2, "expire_at 已过期应主动换链");
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(stats.upstream_restarts >= 1);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn upstream_ignoring_range_falls_back_to_full_download() {
    let tmp = TempDir::new("norange");
    let data = body_of(120_000);
    // supports_range=false → mock 永远回 200 全量，忽略 Range
    let mock = MockUpstream::start(data.clone(), false).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 40 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=5000-5999")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.headers()["content-range"],
        format!("bytes 5000-5999/{}", data.len()).as_str()
    );
    let got = resp.bytes().await.unwrap();
    assert_eq!(got.as_ref(), &data[5000..=5999]);
    cleanup(&proxy).await;
}

// ───────────────────────── keep-alive ─────────────────────────

#[tokio::test]
async fn keep_alive_serves_multiple_range_requests_on_one_connection() {
    let tmp = TempDir::new("keepalive");
    let data = body_of(50_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(test_config(tmp.path(), 32 * 1024, 0));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    let port = proxy.port().unwrap();
    let path = format!("/s/{}", handle.token);

    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    for (start, end) in [(0usize, 9usize), (100, 199)] {
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes={start}-{end}\r\nConnection: keep-alive\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let (status, headers, body) = read_http_response(&mut stream).await;
        assert_eq!(status, 206);
        assert_eq!(
            headers.get("content-range").map(|s| s.as_str()),
            Some(format!("bytes {start}-{end}/{}", data.len()).as_str())
        );
        assert_eq!(
            body.as_slice(),
            &data[start..=end],
            "keep-alive 第二个请求应正确"
        );
    }
    cleanup(&proxy).await;
}

// ───────────────────────── probe_range ─────────────────────────

#[tokio::test]
async fn probe_reports_range_capabilities() {
    let data = body_of(1_000_000);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let report = probe_with_provider(provider, "/v.mp4").await.unwrap();
    assert_eq!(report.drive, "mock:test");
    assert_eq!(report.size, Some(data.len() as u64));
    assert!(report.range_supported, "支持 Range 应报告 true：{report:?}");
    assert!(!report.upstream_ignores_range);
    let head = report.head.as_ref().unwrap();
    assert_eq!(head.status, Some(200));
    assert_eq!(head.accept_ranges.as_deref(), Some("bytes"));
    let first = report.first.as_ref().unwrap();
    assert_eq!(first.status, Some(206));
    let mid = report.mid.as_ref().unwrap();
    assert_eq!(mid.status, Some(206));
    assert!(mid.ok);
    assert!(report.error.is_none(), "不应有整体错误：{report:?}");
}

#[tokio::test]
async fn probe_detects_upstream_ignoring_range() {
    let data = body_of(200_000);
    let mock = MockUpstream::start(data.clone(), false).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let report = probe_with_provider(provider, "/v.mp4").await.unwrap();
    assert!(
        !report.range_supported,
        "忽略 Range 应报告不支持：{report:?}"
    );
    assert!(report.upstream_ignores_range);
    let first = report.first.as_ref().unwrap();
    assert_eq!(first.status, Some(200));
    assert!(!first.ok);
    assert!(report.error.is_some());
}

#[tokio::test]
async fn probe_direct_link_failure_is_reported() {
    struct FailingProvider;
    #[async_trait::async_trait]
    impl LinkProvider for FailingProvider {
        fn cache_key(&self) -> String {
            "failing:test".into()
        }
        async fn direct_link(&self, _p: &str) -> wp_core::Result<DirectLink> {
            Err(wp_core::Error::server(23018, "download file size limit"))
        }
    }
    let report = probe_with_provider(Arc::new(FailingProvider), "/big.mp4")
        .await
        .unwrap();
    assert!(!report.range_supported);
    let err = report.error.unwrap();
    assert!(
        err.contains("23018") || err.contains("size limit"),
        "错误应带原始信息：{err}"
    );
}

// ───────────────────────── HLS 直连（is_hls 契约） ─────────────────────────

struct HlsProvider;

#[async_trait::async_trait]
impl LinkProvider for HlsProvider {
    fn cache_key(&self) -> String {
        "mock:hls".into()
    }
    async fn direct_link(&self, _p: &str) -> wp_core::Result<DirectLink> {
        Ok(DirectLink {
            url: "https://cdn.example.com/v.m3u8?token=abc".into(),
            headers: vec![("Cookie".into(), "c=1".into())],
            expire_at: None,
            size: 0,
            file_name: "大文件.mp4".into(),
            is_hls: true,
        })
    }
}

#[tokio::test]
async fn hls_link_returns_direct_handle_without_proxy_session() {
    let tmp = TempDir::new("hls");
    let proxy = StreamProxy::new(test_config(tmp.path(), 64 * 1024, 0));
    let handle = proxy
        .open_with_provider(Arc::new(HlsProvider), "/大文件.mp4")
        .await
        .unwrap();
    assert!(handle.direct, "HLS 应标记为直连");
    assert_eq!(handle.url, "https://cdn.example.com/v.m3u8?token=abc");
    assert_eq!(handle.display, "大文件.mp4");
    assert_eq!(
        handle.headers,
        vec![("Cookie".to_string(), "c=1".to_string())]
    );
    assert!(handle.token.is_empty(), "直连句柄没有本地 token");
    assert!(
        proxy.stats(&handle.token).is_none(),
        "直连句柄没有代理会话，stats 应为 None"
    );
    assert_eq!(proxy.session_count(), 0, "HLS 不应注册代理会话");
    cleanup(&proxy).await;
}

#[tokio::test]
async fn probe_hls_returns_clear_error() {
    let err = probe_with_provider(Arc::new(HlsProvider), "/大文件.mp4")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("HLS"),
        "HLS 探测应返回明确错误：{err}"
    );
}

// ───────────────────────── 原始 HTTP 响应读取（keep-alive 测试用） ─────────────────────────

async fn read_http_response(stream: &mut TcpStream) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut buf = Vec::new();
    let header_end;
    loop {
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "连接被提前关闭");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        assert!(buf.len() < 64 * 1024, "响应头过大");
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < len {
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    (status, headers, body)
}

// ───────────────────────── task-18：自适应首字节 / seek 优先测试 ─────────────────────────

use std::sync::atomic::AtomicUsize as T18AtomicUsize;

/// 可控速率的上游：每请求固定延迟 + 限速写 body + 最大并发（串行/并行）。
struct RateUpstream {
    url: String,
    hits: Arc<T18AtomicUsize>,
    /// 固定返回的状态码（非空时在延迟后返回该错误，用于制造瞬时/持续失败）。
    forced_status: Arc<Mutex<Option<u16>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RateUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct RateState {
    body: Arc<Vec<u8>>,
    delay: Duration,
    rate_bps: u64,
    sem: Option<Arc<tokio::sync::Semaphore>>,
    hits: Arc<T18AtomicUsize>,
    forced_status: Arc<Mutex<Option<u16>>>,
}

impl RateUpstream {
    async fn start(body: Vec<u8>, delay: Duration, rate_bps: u64, concurrency: usize) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(T18AtomicUsize::new(0));
        let forced_status = Arc::new(Mutex::new(None));
        let st = Arc::new(RateState {
            body: Arc::new(body),
            delay,
            rate_bps,
            sem: if concurrency == 0 {
                None
            } else {
                Some(Arc::new(tokio::sync::Semaphore::new(concurrency)))
            },
            hits: hits.clone(),
            forced_status: forced_status.clone(),
        });
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let st = st.clone();
                tokio::spawn(async move {
                    serve_rate_conn(stream, st).await;
                });
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/file"),
            hits,
            forced_status,
            task,
        }
    }

    fn set_forced_status(&self, status: Option<u16>) {
        *self.forced_status.lock().unwrap() = status;
    }
}

async fn serve_rate_conn(mut stream: TcpStream, st: Arc<RateState>) {
    let Some(req) = read_mock_request(&mut stream).await else {
        return;
    };
    st.hits.fetch_add(1, Ordering::SeqCst);
    let _permit = match &st.sem {
        Some(sem) => match sem.clone().acquire_owned().await {
            Ok(p) => Some(p),
            Err(_) => return,
        },
        None => None,
    };
    if !st.delay.is_zero() {
        tokio::time::sleep(st.delay).await;
    }
    let forced = *st.forced_status.lock().unwrap();
    if let Some(code) = forced {
        let resp =
            format!("HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    let total = st.body.len() as u64;
    let (start, end) = match req.headers.get("range") {
        Some(r) => match range::parse_range_header(r) {
            Ok(spec) => match range::resolve_range(spec, total) {
                Ok((s, e)) => (s, e),
                Err(_) => {
                    let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    return;
                }
            },
            Err(_) => (0, total.saturating_sub(1)),
        },
        None => (0, total.saturating_sub(1)),
    };
    let payload = st.body[start as usize..=end as usize].to_vec();
    let resp = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: {}\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        range::content_range(start, end, total),
        payload.len()
    );
    if stream.write_all(resp.as_bytes()).await.is_err() {
        return;
    }
    if st.rate_bps == 0 {
        let _ = stream.write_all(&payload).await;
    } else {
        // 按速率分片写出：每片 ≤32KB
        let mut off = 0usize;
        let t0 = Instant::now();
        while off < payload.len() {
            let piece = (payload.len() - off).min(32 * 1024);
            if stream.write_all(&payload[off..off + piece]).await.is_err() {
                return;
            }
            off += piece;
            let due = Duration::from_secs_f64(off as f64 * 8.0 / st.rate_bps as f64);
            if let Some(wait) = due.checked_sub(t0.elapsed()) {
                tokio::time::sleep(wait).await;
            }
        }
    }
    let _ = stream.shutdown().await;
}

fn adaptive_config(
    dir: &Path,
    chunk: u64,
    readahead: u64,
    adaptive: bool,
    startup_first: u64,
    seek_priority: bool,
) -> StreamConfig {
    StreamConfig {
        cache_dir: dir.to_path_buf(),
        readahead_bytes: readahead,
        max_cache_bytes: 128 * 1024 * 1024,
        chunk_bytes: chunk,
        parallel_fetches: 2,
        max_link_restarts: 2,
        request_timeout_secs: 20,
        connect_timeout_secs: 3,
        adaptive_chunk: adaptive,
        startup_first_bytes: startup_first,
        seek_priority,
        seek_pause_ms: 400,
        adaptive_weak_mbps: 20.0,
        weak_readahead_bytes: 8 * 1024 * 1024,
        prefetch_all: false,
        failure_breaker_threshold: 2,
    }
}

async fn read_range_via_proxy(url: &str, start: u64, end: u64) -> (u16, Vec<u8>, Duration) {
    let t0 = Instant::now();
    let resp = client()
        .get(url)
        .header("Range", format!("bytes={start}-{end}"))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.bytes().await.unwrap().to_vec();
    (status, body, t0.elapsed())
}

#[test]
fn default_config_enables_task18_adaptive_defaults() {
    let cfg = StreamConfig::default();
    assert!(cfg.adaptive_chunk, "默认应开启自适应分块/首字节");
    assert_eq!(cfg.startup_first_bytes, 1024 * 1024);
    assert!(cfg.seek_priority, "默认应开启 seek 优先");
    assert_eq!(cfg.seek_pause_ms, 400);
    assert_eq!(cfg.adaptive_weak_mbps, 20.0);
    assert_eq!(cfg.weak_readahead_bytes, 32 * 1024 * 1024);
    // Lead 调优后的默认值保持
    assert_eq!(cfg.chunk_bytes, 4 * 1024 * 1024);
    assert_eq!(cfg.readahead_bytes, 128 * 1024 * 1024);
}

#[tokio::test]
async fn adaptive_first_byte_served_before_first_chunk_completes() {
    let tmp = TempDir::new("t18-bootstrap");
    let data = body_of(6 * 1024 * 1024);
    // 2MB/s：完整 4MB 首块需要 ~2s；256KB 引导块应 ~0.15s
    let up = RateUpstream::start(data.clone(), Duration::from_millis(10), 2 * 1024 * 1024, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(adaptive_config(
        tmp.path(),
        4 * 1024 * 1024,
        0,
        true,
        256 * 1024,
        false,
    ));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let (status, body, elapsed) = read_range_via_proxy(&handle.url, 0, 65535).await;
    assert_eq!(status, 206);
    assert_eq!(body.as_slice(), &data[0..=65535]);
    assert!(
        elapsed < Duration::from_millis(1200),
        "自适应首字节应先于完整首块返回：实际 {elapsed:?}（4MB@2MB/s 约需 2s）"
    );
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(
        stats.bootstrap_bytes >= 65536,
        "应记录首字节引导发送：{stats:?}"
    );
    assert!(stats.bootstrap_mbps > 0.0);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn adaptive_disabled_waits_for_full_first_chunk() {
    let tmp = TempDir::new("t18-legacy");
    let data = body_of(6 * 1024 * 1024);
    let up = RateUpstream::start(data.clone(), Duration::from_millis(10), 2 * 1024 * 1024, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(adaptive_config(
        tmp.path(),
        4 * 1024 * 1024,
        0,
        false,
        0,
        false,
    ));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    let (status, body, elapsed) = read_range_via_proxy(&handle.url, 0, 65535).await;
    assert_eq!(status, 206);
    assert_eq!(body.as_slice(), &data[0..=65535]);
    assert!(
        elapsed >= Duration::from_millis(1500),
        "关闭自适应时应等完整 4MB 首块：实际 {elapsed:?}"
    );
    cleanup(&proxy).await;
}

#[tokio::test]
async fn adaptive_small_range_does_not_fetch_full_chunk() {
    let tmp = TempDir::new("t18-small");
    let data = body_of(6 * 1024 * 1024);
    let up = RateUpstream::start(data.clone(), Duration::from_millis(10), 2 * 1024 * 1024, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(adaptive_config(
        tmp.path(),
        4 * 1024 * 1024,
        0,
        true,
        1024 * 1024,
        false,
    ));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    let (status, body, _) = read_range_via_proxy(&handle.url, 0, 1023).await;
    assert_eq!(status, 206);
    assert_eq!(body.as_slice(), &data[0..=1023]);
    let stats = proxy.stats(&handle.token).unwrap();
    // 小 Range 只需引导 1KB，不应触发 4MB 整块下载
    assert_eq!(stats.bootstrap_bytes, 1024);
    assert_eq!(
        stats.downloaded_bytes, 1024,
        "小 Range 不应额外拉 4MB 块：{stats:?}"
    );
    assert_eq!(stats.buffered_bytes, 0, "缓存不应被小请求污染");
    assert_eq!(
        up.hits.load(Ordering::SeqCst),
        1,
        "小 Range 只应有一次上游请求（引导），不应拉整块"
    );
    cleanup(&proxy).await;
}

#[tokio::test]
async fn adaptive_body_correct_across_bootstrap_and_chunks() {
    let tmp = TempDir::new("t18-full");
    let data = body_of(9 * 1024 * 1024 + 12345);
    let up = RateUpstream::start(data.clone(), Duration::from_millis(0), 0, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(adaptive_config(
        tmp.path(),
        4 * 1024 * 1024,
        0,
        true,
        512 * 1024,
        false,
    ));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    // 全量读：跨 bootstrap → 首块 → 后续块
    let resp = client().get(&handle.url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let full = resp.bytes().await.unwrap();
    assert_eq!(full.len(), data.len());
    assert_eq!(full.as_ref(), data.as_slice());
    // 跨块 Range 再校验一次（应命中缓存）
    let (status, body, _) =
        read_range_via_proxy(&handle.url, 4 * 1024 * 1024 - 100, 8 * 1024 * 1024).await;
    assert_eq!(status, 206);
    assert_eq!(
        body.as_slice(),
        &data[4 * 1024 * 1024 - 100..=8 * 1024 * 1024]
    );
    cleanup(&proxy).await;
}

#[tokio::test]
async fn adaptive_weak_network_detected_and_readahead_downgraded() {
    let tmp = TempDir::new("t18-weak");
    let data = body_of(2 * 1024 * 1024);
    // 256KB/s ≈ 2Mbps << 20Mbps 弱网阈值
    let up = RateUpstream::start(data.clone(), Duration::from_millis(0), 256 * 1024, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(adaptive_config(
        tmp.path(),
        4 * 1024 * 1024,
        64 * 1024 * 1024,
        true,
        128 * 1024,
        false,
    ));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    let (status, body, _) = read_range_via_proxy(&handle.url, 0, 65535).await;
    assert_eq!(status, 206);
    assert_eq!(body.as_slice(), &data[0..=65535]);
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(stats.weak_network, "低速首字节应判为弱网：{stats:?}");
    assert_eq!(
        stats.effective_readahead_bytes,
        8 * 1024 * 1024,
        "弱网应把预读窗口降级到 weak_readahead_bytes"
    );
    assert!(stats.bootstrap_mbps < 20.0);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn seek_priority_pauses_prefetch_without_counting_errors() {
    let tmp = TempDir::new("t18-seek");
    let data = body_of(24 * 1024 * 1024);
    let up = RateUpstream::start(data.clone(), Duration::from_millis(20), 0, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(adaptive_config(
        tmp.path(),
        4 * 1024 * 1024,
        64 * 1024 * 1024,
        false,
        0,
        true,
    ));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    // 触发预读
    let _ = read_range_via_proxy(&handle.url, 0, 65535).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    // 远距离 seek（> chunk_bytes）
    let (status, body, _) =
        read_range_via_proxy(&handle.url, 20 * 1024 * 1024, 20 * 1024 * 1024 + 65535).await;
    assert_eq!(status, 206);
    assert_eq!(
        body.as_slice(),
        &data[20 * 1024 * 1024..=20 * 1024 * 1024 + 65535]
    );
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(stats.seek_pauses >= 1, "seek 应触发预读暂停：{stats:?}");
    assert_eq!(stats.errors, 0, "取消的预读任务不应计为错误：{stats:?}");
    cleanup(&proxy).await;
}

// ───────────────────────── task-21：上游 4xx 连续失败熔断 ─────────────────────────

fn breaker_config(
    dir: &Path,
    chunk: u64,
    readahead: u64,
    threshold: usize,
    max_restarts: usize,
) -> StreamConfig {
    let mut cfg = adaptive_config(dir, chunk, readahead, false, 0, false);
    cfg.failure_breaker_threshold = threshold;
    cfg.max_link_restarts = max_restarts;
    cfg
}

#[test]
fn default_config_has_breaker_threshold() {
    assert_eq!(StreamConfig::default().failure_breaker_threshold, 2);
}

#[tokio::test]
async fn permanent_403_trips_breaker_and_stops_prefetch() {
    let tmp = TempDir::new("t21-perm");
    let data = body_of(8 * 1024 * 1024);
    let broken = MockUpstream::start(data.clone(), true).await;
    broken.state.set_forced_status(Some(403));
    let provider = MockProvider::new(broken.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(breaker_config(
        tmp.path(),
        1024 * 1024,
        16 * 1024 * 1024,
        2,
        2,
    ));
    let handle = proxy
        .open_with_provider(provider.clone(), "/no-access.mp4")
        .await
        .unwrap();
    // 首次请求会触发分块下载失败（502 / 或等待中熔断）
    let first = client()
        .get(&handle.url)
        .header("Range", "bytes=0-65535")
        .send()
        .await;
    if let Ok(resp) = first {
        let _ = resp.bytes().await;
    }
    // 等预读/在途任务收敛到熔断
    let mut fatal_stats = None;
    for _ in 0..100 {
        let st = proxy.stats(&handle.token).unwrap();
        if st.fatal {
            fatal_stats = Some(st);
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let stats = fatal_stats.expect("永久 403 应触发熔断");
    assert!(stats.fatal);
    assert!(
        stats.fatal_reason.contains("403") && stats.fatal_reason.contains("熔断"),
        "fatal_reason 应可读：{}",
        stats.fatal_reason
    );
    assert!(stats.consecutive_failures >= 2, "应记录连续失败块数");

    // 熔断后不再发起上游请求/换链：请求数、hits、restarts 都应冻结
    let calls_at_fatal = provider.calls();
    let hits_at_fatal = broken.state.hits();
    let restarts_at_fatal = stats.upstream_restarts;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // 后续 GET 直接 502 + 可读原因
    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-65535")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let body = String::from_utf8_lossy(&resp.bytes().await.unwrap()).to_string();
    assert!(body.contains("已熔断"), "响应体应含熔断原因：{body}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        provider.calls(),
        calls_at_fatal,
        "熔断后不应再换链（direct_link 调用数冻结）"
    );
    assert_eq!(
        broken.state.hits(),
        hits_at_fatal,
        "熔断后不应再发起上游请求"
    );
    let after = proxy.stats(&handle.token).unwrap();
    assert_eq!(after.upstream_restarts, restarts_at_fatal);
    // 换链次数受控：初始 1 次 + 每块 ≤max_restarts 次 × 阈值块数（+并发余量）
    assert!(
        provider.calls() <= 1 + 2 * 2 + 2,
        "换链次数应被熔断限制，实际 {}",
        provider.calls()
    );
    cleanup(&proxy).await;
}

#[tokio::test]
async fn transient_403_with_successful_refresh_does_not_trip() {
    let tmp = TempDir::new("t21-transient");
    let data = body_of(1 * 1024 * 1024);
    let good = MockUpstream::start(data.clone(), true).await;
    let broken = MockUpstream::start(data.clone(), true).await;
    broken.state.set_forced_status(Some(403));
    let provider = MockProvider::with_urls(
        vec![broken.url.clone(), good.url.clone()],
        data.len() as u64,
    );
    // 阈值 1：如果临时 403 被计数就会立刻熔断；应换链成功后成功播放
    let proxy = StreamProxy::new(breaker_config(tmp.path(), 256 * 1024, 0, 1, 2));
    let handle = proxy
        .open_with_provider(provider.clone(), "/v.mp4")
        .await
        .unwrap();
    let (status, body, _) = read_range_via_proxy(&handle.url, 0, 4095).await;
    assert_eq!(status, 206);
    assert_eq!(body.as_slice(), &data[0..=4095]);
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(!stats.fatal, "换链成功不应熔断：{stats:?}");
    assert_eq!(stats.consecutive_failures, 0);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn timeout_not_counted_as_permission_failure() {
    let tmp = TempDir::new("t21-timeout");
    let data = body_of(2 * 1024 * 1024);
    // 每请求延迟 2.5s，客户端读/建连超时 1s → 超时类失败（UpstreamClient 总预算=max(1,1)+1=2s）
    let up = RateUpstream::start(data.clone(), Duration::from_millis(2500), 0, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let mut cfg = breaker_config(tmp.path(), 256 * 1024, 0, 1, 0);
    cfg.request_timeout_secs = 1;
    cfg.connect_timeout_secs = 1;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy
        .open_with_provider(provider, "/slow.mp4")
        .await
        .unwrap();
    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-4095")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502, "上游超时应回 502");
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(!stats.fatal, "超时/网络类不应计入熔断：{stats:?}");
    assert!(stats.errors >= 1);
    cleanup(&proxy).await;
}

#[tokio::test]
async fn breaker_threshold_zero_disables_circuit_breaker() {
    let tmp = TempDir::new("t21-off");
    let data = body_of(4 * 1024 * 1024);
    let broken = MockUpstream::start(data.clone(), true).await;
    broken.state.set_forced_status(Some(403));
    let provider = MockProvider::new(broken.url.clone(), data.len() as u64);
    let mut cfg = breaker_config(tmp.path(), 1024 * 1024, 0, 0, 1);
    cfg.adaptive_chunk = false;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy
        .open_with_provider(provider, "/no-access.mp4")
        .await
        .unwrap();
    let resp = client()
        .get(&handle.url)
        .header("Range", "bytes=0-4095")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(!stats.fatal, "threshold=0 应关闭熔断：{stats:?}");
    cleanup(&proxy).await;
}

#[tokio::test]
async fn normal_file_never_trips_breaker() {
    let tmp = TempDir::new("t21-normal");
    let data = body_of(3 * 1024 * 1024);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    // 阈值 1：正常文件一个失败块都没有，绝不能误熔断
    let proxy = StreamProxy::new(breaker_config(tmp.path(), 256 * 1024, 0, 1, 2));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();
    let (status, body, _) = read_range_via_proxy(&handle.url, 0, data.len() as u64 - 1).await;
    assert_eq!(status, 206);
    assert_eq!(body.as_slice(), data.as_slice());
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(!stats.fatal);
    assert_eq!(stats.consecutive_failures, 0);
    assert!(stats.fatal_reason.is_empty());
    cleanup(&proxy).await;
}

#[tokio::test]
async fn session_rebuild_resets_fatal_and_trips_again_bounded() {
    let tmp = TempDir::new("t24-rebuild");
    let data = body_of(4 * 1024 * 1024);
    let broken = MockUpstream::start(data.clone(), true).await;
    broken.state.set_forced_status(Some(403));
    let provider = MockProvider::new(broken.url.clone(), data.len() as u64);
    let proxy = StreamProxy::new(breaker_config(
        tmp.path(),
        1024 * 1024,
        8 * 1024 * 1024,
        2,
        2,
    ));
    let mut rounds = Vec::new();
    for round in 0..2u32 {
        let handle = proxy
            .open_with_provider(provider.clone(), "/no-access.mp4")
            .await
            .unwrap();
        // 新会话 fatal 应已重置
        let fresh = proxy.stats(&handle.token).unwrap();
        assert!(!fresh.fatal, "第 {round} 轮新会话 fatal 应重置：{fresh:?}");
        // 触发失败并等待熔断
        let _ = client()
            .get(&handle.url)
            .header("Range", "bytes=0-65535")
            .send()
            .await;
        let mut fatal = false;
        for _ in 0..100 {
            if proxy.stats(&handle.token).map(|s| s.fatal).unwrap_or(false) {
                fatal = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let st = proxy.stats(&handle.token).unwrap();
        assert!(fatal, "第 {round} 轮应熔断：{st:?}");
        assert!(st.fatal_reason.contains("403"));
        assert!(st.consecutive_failures >= 2);
        rounds.push((st.upstream_restarts, st.consecutive_failures));
        proxy.close(&handle.token);
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    for (i, (restarts, consec)) in rounds.iter().enumerate() {
        assert!(
            *restarts <= 1 + 2 * 2 + 2,
            "第 {i} 轮换链应被熔断限制：restarts={restarts} consecutive={consec}"
        );
    }
    cleanup(&proxy).await;
}

// ───────────────────────── task-29：prefetch_all 全文件缓存 ─────────────────────────

/// 等待后台预读把整个缓存文件填满（task-29）；超时返回最后一次统计，由调用方断言。
async fn wait_until_complete(
    proxy: &StreamProxy,
    token: &str,
    timeout: Duration,
) -> wp_stream::StreamStats {
    let deadline = Instant::now() + timeout;
    loop {
        let stats = proxy.stats(token).expect("流会话应仍存在");
        if stats.complete || Instant::now() >= deadline {
            return stats;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn default_config_enables_prefetch_all() {
    let cfg = StreamConfig::default();
    assert!(cfg.prefetch_all, "task-29：默认应持续缓存整个文件直到 complete");
    assert_eq!(cfg.readahead_bytes, 128 * 1024 * 1024);
}

/// prefetch_all=true 时，即使 readahead 窗口只有 1 字节（远小于一个块），
/// 后台预读也应把窗口之外的缺失块全部缓存完（含不足一整块的尾块）。
#[tokio::test]
async fn prefetch_all_caches_whole_file_with_tiny_readahead() {
    let tmp = TempDir::new("t29-tiny");
    let chunk = 64 * 1024u64;
    let data = body_of((10 * chunk + 1234) as usize); // 11 块，最后一块不足 chunk
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let mut cfg = test_config(tmp.path(), chunk, 1); // 窗口 1 字节
    cfg.prefetch_all = true;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let stats = wait_until_complete(&proxy, &handle.token, Duration::from_secs(10)).await;
    assert!(
        stats.complete,
        "prefetch_all 应缓存全文件（含窗口外的块）：{stats:?}"
    );
    assert_eq!(stats.buffered_bytes, data.len() as u64);
    assert_eq!(stats.total_bytes, data.len() as u64);

    // 全部块 Ready 后，整文件读取应完全命中缓存、不再打上游，且字节正确
    let hits_before = mock.state.hits();
    let full = client()
        .get(&handle.url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(full.as_ref(), data.as_slice());
    assert_eq!(mock.state.hits(), hits_before, "全文件应已命中缓存");
    cleanup(&proxy).await;
}

/// readahead_bytes=0 仍是「显式关闭后台预读」的总开关（spawn_prefetch 不启动）：
/// 即使 prefetch_all=true 也不会自行全缓存；这是文档化的 opt-out，避免冒烟/基准误下整文件。
#[tokio::test]
async fn prefetch_all_keeps_readahead_zero_as_explicit_off() {
    let tmp = TempDir::new("t29-off");
    let chunk = 64 * 1024u64;
    let data = body_of((4 * chunk) as usize);
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let mut cfg = test_config(tmp.path(), chunk, 0);
    cfg.prefetch_all = true;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    tokio::time::sleep(Duration::from_millis(350)).await;
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(
        !stats.complete,
        "readahead_bytes=0 显式关闭预读，不应自行全缓存：{stats:?}"
    );
    assert_eq!(stats.buffered_bytes, 0);
    assert_eq!(mock.state.hits(), 0, "readahead=0 时后台不应发起任何上游请求");
    cleanup(&proxy).await;
}

/// prefetch_all=false 保持旧窗口语义：只缓存播放位置之后的 readahead 窗口，
/// 窗口外（更后面的块）绝不被预读；窗口随播放位置移动。
#[tokio::test]
async fn prefetch_all_false_keeps_readahead_window_semantics() {
    let tmp = TempDir::new("t29-window");
    let chunk = 64 * 1024u64;
    let data = body_of((7 * chunk) as usize); // 7 块
    let mock = MockUpstream::start(data.clone(), true).await;
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    // test_config 默认 prefetch_all=false；窗口 128KB = 2 块
    let proxy = StreamProxy::new(test_config(tmp.path(), chunk, 2 * chunk));
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let mut buffered = 0u64;
    for _ in 0..100 {
        buffered = proxy.stats(&handle.token).unwrap().buffered_bytes;
        if buffered >= 2 * chunk {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(buffered, 2 * chunk, "旧窗口应只缓存前 2 块：{buffered}");
    // 再等一会：窗口外的块仍不应被预读
    tokio::time::sleep(Duration::from_millis(400)).await;
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(
        !stats.complete,
        "prefetch_all=false 不应越窗缓存全文件：{stats:?}"
    );
    assert_eq!(
        stats.buffered_bytes,
        2 * chunk,
        "旧窗口外的块不应被预读：{stats:?}"
    );
    assert_eq!(mock.state.hits(), 2, "旧窗口只应请求 2 块");

    // 远距离读取后窗口跟随播放位置（只新增目标块，仍不全缓存）
    let (status, body, _) = read_range_via_proxy(&handle.url, 6 * chunk, 6 * chunk + 1023).await;
    assert_eq!(status, 206);
    assert_eq!(
        body.as_slice(),
        &data[(6 * chunk) as usize..(6 * chunk + 1024) as usize]
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(
        !stats.complete,
        "旧窗口语义下移窗后仍不应全缓存：{stats:?}"
    );
    assert_eq!(
        stats.buffered_bytes,
        3 * chunk,
        "旧窗口应只新增 seek 目标块：{stats:?}"
    );
    cleanup(&proxy).await;
}

/// prefetch_all=true 时，预读块遇到瞬时上游失败（500，换链次数 0 直接落 Failed）
/// 也必须重试，最终把全文件缓存完（旧实现跳过 Failed → 永远不 complete）。
#[tokio::test]
async fn prefetch_all_retries_failed_chunks_until_complete() {
    let tmp = TempDir::new("t29-retry");
    let chunk = 64 * 1024u64;
    let data = body_of((8 * chunk) as usize);
    let mock = MockUpstream::start(data.clone(), true).await;
    // 前 2 个上游请求（初始并行预读的 2 块）返回 500，之后恢复
    mock.state.fail_next(2);
    let provider = MockProvider::new(mock.url.clone(), data.len() as u64);
    let mut cfg = test_config(tmp.path(), chunk, chunk);
    cfg.prefetch_all = true;
    cfg.max_link_restarts = 0; // 单块首次失败即进入 Failed，验证预读层重试
    let proxy = StreamProxy::new(cfg);
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let stats = wait_until_complete(&proxy, &handle.token, Duration::from_secs(10)).await;
    assert!(
        stats.complete,
        "瞬时失败后预读应重试并最终全缓存：{stats:?}"
    );
    assert_eq!(stats.buffered_bytes, data.len() as u64);
    assert!(!stats.fatal, "HTTP 500 不应触发权限熔断：{stats:?}");

    let hits_before = mock.state.hits();
    let full = client()
        .get(&handle.url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(full.as_ref(), data.as_slice());
    assert_eq!(mock.state.hits(), hits_before, "完成后应全命中缓存");
    // 8 个块各成功 1 次 + 2 次 500；不应重复下载成功块
    assert!(
        (10..=12).contains(&hits_before),
        "上游请求数应有界（预期 10~12）：{hits_before}"
    );
    cleanup(&proxy).await;
}

/// 远端 seek 后：预读应先覆盖当前位置之后，再回头补齐 seek 之前未缓存的块；
/// 被 seek 取消的在途预读（本用例让其上游返回 500 → 代次检查 → Canceled → Failed）
/// 也必须重试，最终全文件 complete，且取消不计错误。
#[tokio::test]
async fn prefetch_all_after_seek_caches_chunks_before_position() {
    let tmp = TempDir::new("t29-seek");
    let chunk = 64 * 1024u64;
    let n_chunks = 12u64;
    let data = body_of((n_chunks * chunk) as usize);
    // 每请求 100ms：保证 seek 发生在初始预读在途时，seek 前有大量块未缓存
    let up = RateUpstream::start(data.clone(), Duration::from_millis(100), 0, 0).await;
    // 初始预读 0、1 块将收到 500（200ms 时恢复）；seek 后代次已变 → 它们按 Canceled 落 Failed
    up.set_forced_status(Some(500));
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let mut cfg = adaptive_config(tmp.path(), chunk, chunk, false, 0, true);
    cfg.prefetch_all = true;
    cfg.parallel_fetches = 2;
    cfg.seek_pause_ms = 150;
    cfg.max_link_restarts = 2;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    // 等预读确实发起（此时 0、1 块在途）
    let mut started = false;
    for _ in 0..100 {
        if up.hits.load(Ordering::SeqCst) >= 2 {
            started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(started, "预读应已发起初始请求");
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 远距离 seek 到第 8 块（> chunk_bytes → seek 让路 + 代次 +1；此刻初始预读仍在途）
    let target = 8 * chunk;
    let seek_task = tokio::spawn({
        let url = handle.url.clone();
        async move { read_range_via_proxy(&url, target, target + 4095).await }
    });
    // 等初始 0、1 块的上游响应（500）回来并被 seek 代次取消，再恢复上游
    tokio::time::sleep(Duration::from_millis(200)).await;
    up.set_forced_status(None);
    let (status, body, _) = seek_task.await.unwrap();
    assert_eq!(status, 206, "seek 目标读取最终应成功（瞬时 500 经换链恢复）");
    assert_eq!(
        body.as_slice(),
        &data[target as usize..(target + 4096) as usize]
    );

    let stats = wait_until_complete(&proxy, &handle.token, Duration::from_secs(15)).await;
    assert!(
        stats.complete,
        "seek 后应最终缓存全文件（含被取消的旧预读块与 seek 前块）：{stats:?}"
    );
    assert_eq!(stats.buffered_bytes, data.len() as u64);
    assert!(stats.seek_pauses >= 1, "远距离 seek 应触发预读暂停：{stats:?}");
    assert_eq!(stats.errors, 0, "被 seek 取消的预读不应计错误：{stats:?}");

    // 全部命中：读取 seek 之前的块不再打上游，字节正确
    let hits_before = up.hits.load(Ordering::SeqCst);
    let (status, pre_body, _) = read_range_via_proxy(&handle.url, 0, 2 * chunk - 1).await;
    assert_eq!(status, 206);
    assert_eq!(pre_body.as_slice(), &data[..(2 * chunk) as usize]);
    assert_eq!(
        up.hits.load(Ordering::SeqCst),
        hits_before,
        "seek 前块应已由后台补齐并命中缓存"
    );
    let full = client()
        .get(&handle.url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(full.as_ref(), data.as_slice());
    assert_eq!(up.hits.load(Ordering::SeqCst), hits_before);
    cleanup(&proxy).await;
}

/// 自适应 bootstrap 只直发小 Range（不经过 stream_range）时，也必须释放优先块，
/// 否则预读会永远跳过该块 → 永远不 complete（GUI 弱网 cache_wait 会卡在 99%）。
#[tokio::test]
async fn prefetch_all_completes_after_bootstrap_only_range() {
    let tmp = TempDir::new("t29-bootstrap");
    let chunk = 128 * 1024u64;
    let n_chunks = 8u64;
    let data = body_of((n_chunks * chunk) as usize);
    let up = RateUpstream::start(data.clone(), Duration::from_millis(50), 0, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    // adaptive=true：小于 startup_first_bytes 的请求只走 bootstrap 直发
    let mut cfg = adaptive_config(tmp.path(), chunk, chunk, true, 64 * 1024, true);
    cfg.prefetch_all = true;
    cfg.parallel_fetches = 2;
    cfg.seek_pause_ms = 150;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    // 读第 5 块内 32KB：完全由 bootstrap 满足，不会调用 stream_range 清优先块
    let target = 5 * chunk;
    let (status, body, _) =
        read_range_via_proxy(&handle.url, target, target + 32 * 1024 - 1).await;
    assert_eq!(status, 206);
    assert_eq!(
        body.as_slice(),
        &data[target as usize..(target + 32 * 1024) as usize]
    );
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(stats.seek_pauses >= 1, "远距离请求应记录 seek 暂停：{stats:?}");
    assert_eq!(
        stats.bootstrap_bytes,
        32 * 1024,
        "该小范围应由 bootstrap 直发：{stats:?}"
    );

    let stats = wait_until_complete(&proxy, &handle.token, Duration::from_secs(8)).await;
    assert!(
        stats.complete,
        "bootstrap 直发后预读也应最终缓存全文件（含该优先块）：{stats:?}"
    );
    assert_eq!(stats.buffered_bytes, data.len() as u64);
    assert_eq!(stats.errors, 0);
    assert!(
        stats.weak_network,
        "该慢链路应被判为弱网（验证弱网下降级不阻断全文件缓存）：{stats:?}"
    );
    assert_eq!(
        stats.effective_readahead_bytes, chunk,
        "弱网降级窗口仍被记录（但不限制 prefetch_all 的全文件缓存）：{stats:?}"
    );

    // 该目标块应已由后台补齐，完整读取不再打上游
    let hits_before = up.hits.load(Ordering::SeqCst);
    let (status, got, _) = read_range_via_proxy(&handle.url, target, target + chunk - 1).await;
    assert_eq!(status, 206);
    assert_eq!(
        got.as_slice(),
        &data[target as usize..(target + chunk) as usize]
    );
    assert_eq!(
        up.hits.load(Ordering::SeqCst),
        hits_before,
        "优先块应由后台预读缓存命中"
    );
    cleanup(&proxy).await;
}

/// 上游持续失败（500）时：prefetch_all 应指数退避重试（既不永久放弃，也不每个 tick 刷请求），
/// 关闭会话后不再发起新请求。
#[tokio::test]
async fn prefetch_all_backs_off_on_persistent_failures_and_stops_on_close() {
    let tmp = TempDir::new("t29-backoff");
    let chunk = 64 * 1024u64;
    let data = body_of((16 * chunk) as usize); // 16 块，若每 tick 重试会远超上限
    let broken = MockUpstream::start(data.clone(), true).await;
    broken.state.set_forced_status(Some(500));
    let provider = MockProvider::new(broken.url.clone(), data.len() as u64);
    let mut cfg = test_config(tmp.path(), chunk, chunk);
    cfg.prefetch_all = true;
    cfg.max_link_restarts = 0;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    // 首次 2 个并行预读失败 + 退避后至少再重试一轮；但不能每个 tick 都重试/扫遍所有块
    tokio::time::sleep(Duration::from_millis(900)).await;
    let hits = broken.state.hits();
    assert!(
        (4..=10).contains(&hits),
        "持续 500 时应退避重试（预期 4~10 次请求），实际 {hits}"
    );
    let stats = proxy.stats(&handle.token).unwrap();
    assert!(!stats.complete, "持续失败时不应假装完成：{stats:?}");
    assert_eq!(stats.buffered_bytes, 0);
    assert!(!stats.fatal, "HTTP 500 不应触发权限熔断：{stats:?}");

    proxy.close(&handle.token);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let hits_after_close = broken.state.hits();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        broken.state.hits(),
        hits_after_close,
        "关闭会话后不应再发起预读请求"
    );
    assert!(proxy.stats(&handle.token).is_none(), "关闭后会话应移除");
    cleanup(&proxy).await;
}

/// 上游正常但较慢时，关闭会话后预读应停止：只允许关闭瞬间在途的请求收尾，
/// 之后不再 spawn 新块，直到会话移除。
#[tokio::test]
async fn prefetch_all_stops_spawning_after_close() {
    let tmp = TempDir::new("t29-close");
    let chunk = 64 * 1024u64;
    let data = body_of((24 * chunk) as usize);
    let up = RateUpstream::start(data.clone(), Duration::from_millis(60), 0, 0).await;
    let provider = MockProvider::new(up.url.clone(), data.len() as u64);
    let mut cfg = test_config(tmp.path(), chunk, chunk);
    cfg.prefetch_all = true;
    cfg.parallel_fetches = 2;
    let proxy = StreamProxy::new(cfg);
    let handle = proxy.open_with_provider(provider, "/v.mp4").await.unwrap();

    let mut some = false;
    for _ in 0..100 {
        if proxy
            .stats(&handle.token)
            .map(|s| s.buffered_bytes > 0)
            .unwrap_or(false)
        {
            some = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(some, "预读应已缓存部分块");
    let before_close = proxy.stats(&handle.token).unwrap();
    assert!(
        !before_close.complete,
        "测试应在预读未完成时关闭：{before_close:?}"
    );

    proxy.close(&handle.token);
    tokio::time::sleep(Duration::from_millis(250)).await; // 关闭时在途请求（≤parallel_fetches）收尾
    let hits_settled = up.hits.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        up.hits.load(Ordering::SeqCst),
        hits_settled,
        "关闭后不应继续 spawn 新预读请求"
    );
    assert!(proxy.stats(&handle.token).is_none(), "关闭后会话应移除");
    cleanup(&proxy).await;
}

/// P1 回归（cache_wait 完成路径）：整文件缓存完成 → close 会话 → 切本地播放 `.data`。
/// 之后打开别的网盘文件（总占用超 max_cache_bytes）时：
/// * 容量未超限时不得清理任何 dead 缓存；
/// * 超限时「最近完成」自动 pin 保护刚切本地播放的 `.data`，而不是一 open 就删掉/留孤儿；
/// * 下一个完整缓存关闭后自动 pin 让位，旧的才会被 LRU 清理；显式 unpin 可立即释放。
#[tokio::test]
async fn completed_cache_survives_close_and_new_session_until_unpinned() {
    let tmp = TempDir::new("t29-pin");
    let chunk = 64 * 1024u64;
    let data = body_of((4 * chunk) as usize); // 256KB / 文件（4 块）
    let mock = MockUpstream::start(data.clone(), true).await;
    let mut cfg = test_config(tmp.path(), chunk, chunk);
    cfg.prefetch_all = true;
    cfg.max_cache_bytes = 400 * 1024; // 两个文件 512KB > 400KB，制造 LRU 压力
    let proxy = StreamProxy::new(cfg);
    let open = |path: &'static str| {
        let proxy = &proxy;
        let mock = &mock;
        let data = &data;
        async move {
            proxy
                .open_with_provider(
                    MockProvider::new(mock.url.clone(), data.len() as u64),
                    path,
                )
                .await
                .unwrap()
        }
    };

    // A：整文件缓存完成 → 记录 .data 路径 → close（GUI cache_wait 随即切本地播放）
    let a = open("/a.mp4").await;
    let a_stats = wait_until_complete(&proxy, &a.token, Duration::from_secs(10)).await;
    assert!(a_stats.complete, "A 应整文件缓存完成：{a_stats:?}");
    let a_path = proxy.cache_snapshot(&a.token).unwrap().data_path;
    assert!(a_path.is_file());
    proxy.close(&a.token);
    assert!(proxy.stats(&a.token).is_none());
    assert!(
        proxy.is_cache_pinned(&a_path),
        "完整缓存 close 后应自动固定为最近完成缓存"
    );

    // 打开新文件 B（总占用 512KB > 400KB）：A 的 .data 不应被 LRU 清理，且字节完整可读
    let b = open("/b.mp4").await;
    assert!(
        a_path.is_file(),
        "打开新文件/触发 LRU 后，已切本地播放的 .data 必须仍在"
    );
    assert_eq!(
        std::fs::read(&a_path).expect("本地播放缓存文件应可读"),
        data,
        "本地播放的 .data 内容应完整"
    );
    let b_stats = wait_until_complete(&proxy, &b.token, Duration::from_secs(10)).await;
    assert!(b_stats.complete, "B 应整文件缓存完成：{b_stats:?}");
    let b_path = proxy.cache_snapshot(&b.token).unwrap().data_path;

    // B 完成并关闭 → 自动 pin 让位给 B；旧的 A 变为可淘汰且超限 → 被 LRU 清理
    proxy.close(&b.token);
    assert!(
        !a_path.exists(),
        "自动 pin 让位后，旧的最近完成缓存应可被 LRU 清理"
    );
    assert!(b_path.is_file(), "新的最近完成缓存 B 应保留");
    assert!(proxy.is_cache_pinned(&b_path));

    // 打开 C：B 是最近完成自动 pin → 应保留；再完成 C 并显式 pin → 关闭后 B 让位被清理
    let c = open("/c.mp4").await;
    assert!(b_path.is_file(), "最近完成的 B 应受自动 pin 保护");
    let c_stats = wait_until_complete(&proxy, &c.token, Duration::from_secs(10)).await;
    assert!(c_stats.complete);
    let c_path = proxy.cache_snapshot(&c.token).unwrap().data_path;
    assert!(proxy.pin_cache(&c_path), "显式 pin 应成功");
    proxy.close(&c.token);
    assert!(!b_path.exists(), "旧自动 pin 让位后 B 应被清理");
    assert!(c_path.is_file());
    assert!(proxy.is_cache_pinned(&c_path));

    // 打开 D：总占用 C(256)+D(256) > 400 → C 受保护仍在；显式 unpin C 后立即被清理
    let d = open("/d.mp4").await;
    let d_path = proxy.cache_snapshot(&d.token).unwrap().data_path;
    assert!(c_path.is_file(), "已 pin 的 C 不应被新 open 的 LRU 清理");
    assert!(proxy.unpin_cache(&c_path), "解除固定应返回 true");
    assert!(
        !c_path.exists(),
        "解除固定且仍超限时应立即被 LRU 清理"
    );
    assert!(!proxy.is_cache_pinned(&c_path));
    assert!(d_path.is_file(), "使用中的 D 不应被清理");
    cleanup(&proxy).await;
}
