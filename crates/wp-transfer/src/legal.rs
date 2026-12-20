//! 「内容一致优先」基础与 XIU2 tracker 列表缓存。
//!
//! 本模块只做两件事，全部与 UI 无关、可单独测试：
//!
//! 1. **内容指纹**：对本地文件计算整文件 SHA-256 / MD5，以及只采样头尾与 25% / 50% / 75%
//!    位置的快速 SHA-256（`quick_sha256`，用于秒级初筛超大视频）；把指纹写成旁路
//!    `<文件>.wpmeta.json`，并追加到内容索引 JSONL（记录每个 sha256 对应哪些本地路径）。
//! 2. **Tracker 管理**：解析 / 读取 / 抓取 XIU2 TrackersListCollection 的 best / all 列表，
//!    缓存到本地 `best.txt`、`all.txt` 与 `meta.json`，带过期时间与多源回退。
//!
//! # 快速指纹（`quick_sha256`）的采样规则
//!
//! 按下面的顺序把字节拼成一条流，再做一次 SHA-256（不额外混入偏移量或文件大小）：
//!
//! 1. 文件头 `min(size, 1 MiB)`；
//! 2. 偏移 `size * 25 / 100`、`size * 50 / 100`、`size * 75 / 100` 处各取 `min(64 KiB, 剩余)`；
//! 3. 文件尾最后 `min(size, 1 MiB)`。
//!
//! 小于 2 MiB 的文件各段会重叠，按规则照常拼接；空文件的 `quick_sha256` 即空串的 SHA-256。
//! 该值只用于快速初筛，最终一致性仍以整文件 `sha256` 为准。
//!
//! # 哈希实现
//!
//! workspace 里虽然已有 `sha2` / `md-5`，但 `wp-transfer` 的 `Cargo.toml` 没有直接依赖它们，
//! 而本模块的写范围仅限 `legal.rs` 一个文件，所以在文件内内置两份标准算法的最小实现
//! （SHA-256 / MD5），用公开测试向量校验（见文末 `tests`），不新增任何依赖。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use wp_core::{Error, Result};

// ───────────────────────────── tracker 常量 ─────────────────────────────

/// 首选 best 列表（trackerslist.com 镜像）。
pub const DEFAULT_BEST_URL: &str = "https://cf.trackerslist.com/best.txt";
/// 首选 all 列表（trackerslist.com 镜像）。
pub const DEFAULT_ALL_URL: &str = "https://cf.trackerslist.com/all.txt";
/// 第一回退：XIU2/TrackersListCollection 的 raw.githubusercontent.com 地址（best）。
pub const FALLBACK_BEST_URL: &str =
    "https://raw.githubusercontent.com/XIU2/TrackersListCollection/master/best.txt";
/// 第一回退：XIU2/TrackersListCollection 的 raw.githubusercontent.com 地址（all）。
pub const FALLBACK_ALL_URL: &str =
    "https://raw.githubusercontent.com/XIU2/TrackersListCollection/master/all.txt";
/// 第二回退：jsDelivr CDN 镜像（best）。
pub const JSDELIVR_BEST_URL: &str =
    "https://cdn.jsdelivr.net/gh/XIU2/TrackersListCollection@master/best.txt";
/// 第二回退：jsDelivr CDN 镜像（all）。
pub const JSDELIVR_ALL_URL: &str =
    "https://cdn.jsdelivr.net/gh/XIU2/TrackersListCollection@master/all.txt";

/// best 列表的抓取顺序：默认源 → GitHub raw → jsDelivr。
pub const TRACKER_BEST_URLS: [&str; 3] = [DEFAULT_BEST_URL, FALLBACK_BEST_URL, JSDELIVR_BEST_URL];
/// all 列表的抓取顺序：默认源 → GitHub raw → jsDelivr。
pub const TRACKER_ALL_URLS: [&str; 3] = [DEFAULT_ALL_URL, FALLBACK_ALL_URL, JSDELIVR_ALL_URL];

/// 单个 tracker 列表 URL 的请求超时（约 20 秒）。
const TRACKER_FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// 单个列表响应体上限（防止异常大响应拖垮内存；正常列表仅几十 KB）。
const TRACKER_MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;
/// 缓存元数据文件名（位于 tracker 缓存目录内）。
const TRACKER_META_FILE: &str = "meta.json";

// ───────────────────────────── 内容指纹 ─────────────────────────────

/// 一个本地文件的内容指纹。
///
/// * `size`：文件字节数；
/// * `sha256` / `md5`：整文件哈希（小写十六进制）；
/// * `quick_sha256`：采样快速哈希（小写十六进制），规则见模块文档。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ContentFingerprint {
    /// 文件大小（字节）。
    pub size: u64,
    /// 整文件 SHA-256（小写十六进制，64 字符）。
    pub sha256: String,
    /// 整文件 MD5（小写十六进制，32 字符）。
    pub md5: String,
    /// 采样快速 SHA-256（小写十六进制，64 字符）。
    pub quick_sha256: String,
}

/// 当前 Unix 时间（秒）。时钟异常（早于 1970）时返回 0。
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 计算本地文件的完整内容指纹（阻塞 I/O；请勿在 async 任务里直接调用，必要时用
/// `tokio::task::spawn_blocking` 包一层）。
///
/// 整文件 SHA-256 与 MD5 共用一次 4 MiB 缓冲的顺序读取；快速 SHA-256 按模块文档的
/// 采样规则另读约 2 MiB + 192 KiB。文件在计算期间被改写（读到的字节数与元数据大小
/// 不一致）会返回错误，避免产出「张冠李戴」的指纹。
pub fn fingerprint_file(path: &Path) -> Result<ContentFingerprint> {
    let meta = fs::metadata(path)
        .map_err(|e| Error::other(format!("读取文件信息失败（{}）：{e}", path.display())))?;
    if !meta.is_file() {
        return Err(Error::other(format!(
            "无法计算内容指纹：不是普通文件（{}）",
            path.display()
        )));
    }
    let size = meta.len();

    let mut file = File::open(path)
        .map_err(|e| Error::other(format!("打开文件失败（{}）：{e}", path.display())))?;

    // 4 MiB 缓冲：整文件 SHA-256 / MD5 一起算，只读一遍。
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut sha = Sha256::new();
    let mut md5 = Md5::new();
    let mut read_total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| Error::other(format!("读取文件失败（{}）：{e}", path.display())))?;
        if n == 0 {
            break;
        }
        read_total += n as u64;
        sha.update(&buf[..n]);
        md5.update(&buf[..n]);
    }
    if read_total != size {
        return Err(Error::other(format!(
            "文件在计算内容指纹期间发生变化（{}）：元数据 {} 字节，实际读到 {} 字节",
            path.display(),
            size,
            read_total
        )));
    }

    let quick = quick_hash(&mut file, size, &mut buf, path)?;

    Ok(ContentFingerprint {
        size,
        sha256: hex_encode(&sha.finalize()),
        md5: hex_encode(&md5.finalize()),
        quick_sha256: hex_encode(&quick),
    })
}

/// 校验文件的整文件 SHA-256 是否与 `expected` 一致（大小写不敏感，会 trim 两端空白）。
///
/// 通过时返回刚算出的 [`ContentFingerprint`]；不一致返回 [`wp_core::Error::other`]，
/// 错误信息包含「内容校验失败」与期望/实际值。
pub fn verify_sha256(path: &Path, expected: &str) -> Result<ContentFingerprint> {
    let expected = expected.trim();
    if expected.is_empty() {
        return Err(Error::other("内容校验失败：期望的 SHA-256 为空"));
    }
    let fp = fingerprint_file(path)?;
    if !fp.sha256.eq_ignore_ascii_case(expected) {
        return Err(Error::other(format!(
            "内容校验失败：SHA-256 不一致（期望 {}，实际 {}，文件 {}）",
            expected,
            fp.sha256,
            path.display()
        )));
    }
    Ok(fp)
}

/// 旁路元数据文件路径：`<file>.wpmeta.json`（例如 `a.mp4` → `a.mp4.wpmeta.json`）。
pub fn sidecar_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".wpmeta.json");
    PathBuf::from(name)
}

/// 写入旁路元数据 JSON：指纹字段展平 + `path` / `source` / `verified_at`。
///
/// `path` 原样记录传入的路径（`to_string_lossy`，不做 canonicalize，避免 Windows 下
/// 出现 `\\?\` 前缀导致比对不一致）；`verified_at` 为写入时的 Unix 秒。返回旁路文件
/// 的完整路径。
pub fn write_sidecar(path: &Path, fp: &ContentFingerprint, source: &str) -> Result<PathBuf> {
    let out_path = sidecar_path(path);
    let record = SidecarRecord {
        size: fp.size,
        sha256: &fp.sha256,
        md5: &fp.md5,
        quick_sha256: &fp.quick_sha256,
        path: path.to_string_lossy().into_owned(),
        source,
        verified_at: now_unix(),
    };
    let text = serde_json::to_string_pretty(&record)?;
    if let Some(parent) = out_path.parent() {
        ensure_dir(parent, "写入旁路元数据")?;
    }
    fs::write(&out_path, text.as_bytes())
        .map_err(|e| Error::other(format!("写入旁路元数据失败（{}）：{e}", out_path.display())))?;
    Ok(out_path)
}

/// 追加一行到内容索引 JSONL：`{sha256, md5, quick_sha256, size, path, source, verified_at}`。
///
/// * 索引文件不存在会自动创建（含父目录）；已有内容末尾缺换行时先补换行再追加；
/// * `path` 原样记录传入的 `local_path`（`to_string_lossy`）；
/// * 若索引里已存在「同一 sha256 + 同一 path」的记录则直接跳过（幂等，不重复写）；
/// * 单次写一行，追加模式打开，不重写已有内容。
pub fn append_content_index(
    index_path: &Path,
    fp: &ContentFingerprint,
    local_path: &Path,
    source: &str,
) -> Result<()> {
    let entry = ContentIndexEntry {
        sha256: fp.sha256.clone(),
        md5: fp.md5.clone(),
        quick_sha256: fp.quick_sha256.clone(),
        size: fp.size,
        path: local_path.to_string_lossy().into_owned(),
        source: source.to_string(),
        verified_at: now_unix(),
    };

    // 读已有索引做去重（容忍损坏行：解析失败的行忽略，不影响后续追加）。
    let existing = match fs::read(index_path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(Error::other(format!(
                "读取内容索引失败（{}）：{e}",
                index_path.display()
            )));
        }
    };
    for line in existing.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(old) = serde_json::from_str::<ContentIndexEntry>(line) {
            if old.sha256.eq_ignore_ascii_case(&entry.sha256)
                && (old.path == entry.path || Path::new(&old.path) == local_path)
            {
                return Ok(());
            }
        }
    }

    let mut payload = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        payload.push('\n');
    }
    payload.push_str(&serde_json::to_string(&entry)?);
    payload.push('\n');

    if let Some(parent) = index_path.parent() {
        ensure_dir(parent, "写入内容索引")?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(index_path)
        .map_err(|e| Error::other(format!("打开内容索引失败（{}）：{e}", index_path.display())))?;
    file.write_all(payload.as_bytes())
        .map_err(|e| Error::other(format!("写入内容索引失败（{}）：{e}", index_path.display())))?;
    file.flush()
        .map_err(|e| Error::other(format!("刷新内容索引失败（{}）：{e}", index_path.display())))?;
    Ok(())
}

/// 旁路元数据 JSON 的结构（字段顺序固定，便于人工查看）。
#[derive(Debug, Serialize)]
struct SidecarRecord<'a> {
    size: u64,
    sha256: &'a str,
    md5: &'a str,
    quick_sha256: &'a str,
    path: String,
    source: &'a str,
    verified_at: i64,
}

/// 内容索引 JSONL 单行结构（字段顺序与任务约定一致）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ContentIndexEntry {
    sha256: String,
    md5: String,
    quick_sha256: String,
    size: u64,
    path: String,
    source: String,
    verified_at: i64,
}

/// 创建目录（空路径视为「当前目录」，直接跳过）。
fn ensure_dir(dir: &Path, action: &str) -> Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir)
        .map_err(|e| Error::other(format!("{action}失败：无法创建目录（{}）：{e}", dir.display())))
}

// ───────────────────────────── 快速指纹采样 ─────────────────────────────

const MIB: u64 = 1024 * 1024;
const QUICK_HEAD_LEN: u64 = MIB;
const QUICK_SAMPLE_LEN: u64 = 64 * 1024;
const QUICK_TAIL_LEN: u64 = MIB;
/// 快速指纹的采样百分比：25% / 50% / 75%。
const QUICK_SAMPLE_PERCENTS: [u64; 3] = [25, 50, 75];

/// 快速指纹的读取区间 `(offset, len)`，顺序即哈希输入顺序：
/// 头 1 MiB → 25% / 50% / 75% 各 64 KiB → 尾 1 MiB。
fn quick_regions(size: u64) -> Vec<(u64, usize)> {
    let mut regions = Vec::with_capacity(5);
    regions.push((0, size.min(QUICK_HEAD_LEN) as usize));
    for pct in QUICK_SAMPLE_PERCENTS {
        let offset = size.saturating_mul(pct) / 100;
        let len = size.saturating_sub(offset).min(QUICK_SAMPLE_LEN);
        regions.push((offset, len as usize));
    }
    let tail_offset = size.saturating_sub(QUICK_TAIL_LEN);
    regions.push((tail_offset, (size - tail_offset) as usize));
    regions
}

/// 按 [`quick_regions`] 的顺序把采样字节喂给 SHA-256。`buf` 由调用方复用。
fn quick_hash(file: &mut File, size: u64, buf: &mut [u8], path: &Path) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    for (offset, len) in quick_regions(size) {
        if len == 0 {
            continue;
        }
        file.seek(SeekFrom::Start(offset)).map_err(|e| {
            Error::other(format!(
                "快速指纹定位失败（{}，偏移 {offset}）：{e}",
                path.display()
            ))
        })?;
        let mut remaining = len;
        while remaining > 0 {
            let want = remaining.min(buf.len());
            file.read_exact(&mut buf[..want]).map_err(|e| {
                Error::other(format!(
                    "快速指纹读取失败（{}，偏移 {offset}）：{e}",
                    path.display()
                ))
            })?;
            hasher.update(&buf[..want]);
            remaining -= want;
        }
    }
    Ok(hasher.finalize())
}

// ───────────────────────────── 私有哈希实现 ─────────────────────────────

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// MD5 每轮循环左移位数。
const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

/// 小写十六进制编码。
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// 标准 SHA-256（FIPS 180-4）的流式最小实现。
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            self.compress(&block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        let pad = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        if pad > 0 {
            let zeros = [0u8; 64];
            self.update(&zeros[..pad]);
        }
        self.update(&bit_len.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// 标准 MD5（RFC 1321）的流式最小实现。
struct Md5 {
    state: [u32; 4],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Md5 {
    fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            self.compress(&block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize(mut self) -> [u8; 16] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        let pad = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        if pad > 0 {
            let zeros = [0u8; 64];
            self.update(&zeros[..pad]);
        }
        self.update(&bit_len.to_le_bytes());
        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }

        let mut a = self.state[0];
        let mut b = self.state[1];
        let mut c = self.state[2];
        let mut d = self.state[3];
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | ((!b) & d), i),
                1 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let sum = a
                .wrapping_add(f)
                .wrapping_add(MD5_K[i])
                .wrapping_add(m[g]);
            let rotated = sum.rotate_left(MD5_S[i]);
            let old_d = d;
            d = c;
            c = b;
            b = b.wrapping_add(rotated);
            a = old_d;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

// ───────────────────────────── tracker 列表 ─────────────────────────────

/// tracker 缓存集合（同时是 `meta.json` 的序列化结构）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackerSet {
    /// best 列表（优先使用的精选 tracker）。
    pub best: Vec<String>,
    /// all 列表（全集）。
    pub all: Vec<String>,
    /// 最近一次成功抓取（或部分保留旧缓存时写入）的 Unix 秒。
    pub updated_at: i64,
    /// 实际成功抓取所用的 URL（按 best、all 的顺序）。
    pub sources: Vec<String>,
}

/// 解析 tracker 文本：逐行 trim、忽略空行与 `#` 注释（整行注释或空白后的行内注释）、
/// 只接受 `http://` / `https://` / `udp://` / `ws://` / `wss://` 开头且 scheme 后非空的
/// 单 URL 行，按首次出现顺序去重。
pub fn parse_tracker_lines(text: &str) -> Vec<String> {
    const SCHEMES: [&str; 5] = ["http://", "https://", "udp://", "ws://", "wss://"];

    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_start_matches('\u{feff}').trim();
        let line = strip_tracker_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        // 一行一个 URL；中间含空白（例如误把多列/说明文字连在一起）的整行忽略。
        if line.chars().any(char::is_whitespace) {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        let rest = SCHEMES.iter().find_map(|scheme| {
            lower
                .strip_prefix(*scheme)
                .map(|rest| (*scheme, rest))
        });
        let Some((_, rest)) = rest else {
            continue;
        };
        // `http://` 后面必须还有内容，且不能是 `http:///path` 这种空 host。
        if rest.is_empty() || rest.starts_with('/') {
            continue;
        }
        if seen.insert(line.to_string()) {
            out.push(line.to_string());
        }
    }
    out
}

/// 去掉 `#` 注释：行首 `#`，或前面紧邻空白的 `#` 开始算注释；URL fragment（`#` 紧跟
/// 非空白字符，如 `wss://host/announce#frag`）保留。
fn strip_tracker_comment(line: &str) -> &str {
    let mut prev_ws = true;
    for (idx, ch) in line.char_indices() {
        if ch == '#' && prev_ws {
            return line[..idx].trim_end();
        }
        prev_ws = ch.is_whitespace();
    }
    line
}

/// tracker 缓存目录下的两个列表文件：`(best.txt, all.txt)`。
pub fn tracker_files(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join("best.txt"), dir.join("all.txt"))
}

/// 读取并解析单个 tracker 文本文件；不存在 / 读失败 / 无有效行返回空 Vec。
fn read_tracker_file(path: &Path) -> Vec<String> {
    match fs::read_to_string(path) {
        Ok(text) => parse_tracker_lines(&text),
        Err(_) => Vec::new(),
    }
}

/// 读取本地缓存的 tracker 列表。
///
/// * `mode == "all"`（忽略大小写与两端空白）：读 `all.txt`，解析为空则回退 `best.txt`；
/// * 其它（含 `"best"`）：读 `best.txt`，解析为空则回退 `all.txt`；
/// * 文件不存在或没有有效行都按「空」处理；结果按首次出现顺序去重。
pub fn load_trackers(dir: &Path, mode: &str) -> Vec<String> {
    let (best_path, all_path) = tracker_files(dir);
    let want_all = mode.trim().eq_ignore_ascii_case("all");
    let (primary, fallback) = if want_all {
        (&all_path, &best_path)
    } else {
        (&best_path, &all_path)
    };
    let lines = read_tracker_file(primary);
    if !lines.is_empty() {
        return lines;
    }
    read_tracker_file(fallback)
}

/// 读取 `meta.json`；不存在或损坏返回 `None`。
fn read_tracker_meta(dir: &Path) -> Option<TrackerSet> {
    let text = fs::read_to_string(dir.join(TRACKER_META_FILE)).ok()?;
    serde_json::from_str::<TrackerSet>(&text).ok()
}

/// 把内存中的缓存集合落盘：`best.txt`、`all.txt`（每行一个 tracker + 换行）与
/// `meta.json`（`TrackerSet` 的 JSON，即含 best/all/updated_at/sources）。
fn write_tracker_cache(dir: &Path, set: &TrackerSet) -> Result<()> {
    ensure_dir(dir, "写入 tracker 缓存")?;
    let (best_path, all_path) = tracker_files(dir);
    write_tracker_lines(&best_path, &set.best)?;
    write_tracker_lines(&all_path, &set.all)?;
    let meta_path = dir.join(TRACKER_META_FILE);
    let meta = serde_json::to_string_pretty(set)?;
    fs::write(&meta_path, meta.as_bytes()).map_err(|e| {
        Error::other(format!(
            "写入 tracker 元数据失败（{}）：{e}",
            meta_path.display()
        ))
    })?;
    Ok(())
}

/// 写一个 tracker 列表文件（末尾带换行；空列表写成空文件）。
fn write_tracker_lines(path: &Path, lines: &[String]) -> Result<()> {
    let mut text = String::new();
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    fs::write(path, text.as_bytes())
        .map_err(|e| Error::other(format!("写入 tracker 列表失败（{}）：{e}", path.display())))
}

/// 从本地缓存目录组装 [`TrackerSet`]（永不报错，缺什么算什么）。
///
/// 列表以 `best.txt` / `all.txt` 为准；两个文件都拿不到有效行时退回 `meta.json` 里
/// 内嵌的 best/all 向量（容忍列表文件被误删）。`updated_at` / `sources` 取自 `meta.json`
/// （缺失时为 0 / 空）。best 与 all 互为空回退，与 [`load_trackers`] 的语义一致。
fn load_cached_set(dir: &Path) -> TrackerSet {
    let meta = read_tracker_meta(dir);
    let (best_path, all_path) = tracker_files(dir);
    let mut best = read_tracker_file(&best_path);
    let mut all = read_tracker_file(&all_path);
    if best.is_empty() && all.is_empty() {
        if let Some(meta) = &meta {
            best = meta.best.clone();
            all = meta.all.clone();
        }
    }
    if best.is_empty() {
        best = all.clone();
    }
    if all.is_empty() {
        all = best.clone();
    }
    match meta {
        Some(meta) => TrackerSet {
            best,
            all,
            updated_at: meta.updated_at,
            sources: meta.sources,
        },
        None => TrackerSet {
            best,
            all,
            updated_at: 0,
            sources: Vec::new(),
        },
    }
}

/// 缓存是否仍在 `max_age_secs` 内（`max_age_secs == 0` 表示永不过期判定为「不新鲜」，
/// 即强制尝试更新；`updated_at` 晚于当前时间按 0 秒前处理，容忍时钟回拨）。
fn tracker_cache_fresh(meta: &TrackerSet, now: i64, max_age_secs: u64) -> bool {
    if max_age_secs == 0 {
        return false;
    }
    let age = now.saturating_sub(meta.updated_at).max(0) as u64;
    age < max_age_secs
}

/// 按顺序尝试一组 URL 抓取一个 tracker 列表，返回 `(行, 成功的 URL)`。
///
/// 单个 URL 超时约 20 秒；HTTP 非 2xx、网络错误、响应为空或解析后没有有效 tracker 都
/// 视为该源失败并继续下一个源。全部失败返回拼接后的错误说明。
async fn fetch_tracker_list(
    client: &reqwest::Client,
    urls: &[&str],
) -> std::result::Result<(Vec<String>, String), String> {
    let mut errors: Vec<String> = Vec::new();
    for url in urls {
        let response = client
            .get(*url)
            .timeout(TRACKER_FETCH_TIMEOUT)
            .header(reqwest::header::USER_AGENT, "wp-transfer/1.0")
            .send()
            .await;
        let response = match response {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{url}：请求失败（{e}）"));
                continue;
            }
        };
        let status = response.status();
        if !status.is_success() {
            errors.push(format!("{url}：HTTP {status}"));
            continue;
        }
        if let Some(len) = response.content_length() {
            if len > TRACKER_MAX_BODY_BYTES {
                errors.push(format!("{url}：响应过大（{len} 字节）"));
                continue;
            }
        }
        let text = match response.text().await {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{url}：读取响应失败（{e}）"));
                continue;
            }
        };
        if text.len() as u64 > TRACKER_MAX_BODY_BYTES {
            errors.push(format!("{url}：响应过大（{} 字节）", text.len()));
            continue;
        }
        let lines = parse_tracker_lines(&text);
        if lines.is_empty() {
            errors.push(format!("{url}：响应中没有可用 tracker"));
            continue;
        }
        return Ok((lines, (*url).to_string()));
    }
    Err(errors.join("；"))
}

/// 抓取最新 tracker 列表并写入缓存目录的 `best.txt` / `all.txt` / `meta.json`。
///
/// * best、all 各自按 `默认源 → raw.githubusercontent.com → jsDelivr` 依次回退；
/// * 两个列表都抓取失败：返回 `Err`（不改动磁盘上的旧缓存，由 [`ensure_trackers`] 决定
///   是否沿用 stale 缓存）；
/// * 只有一个列表抓取失败：保留该列表的旧缓存（`best.txt` / `all.txt` 或 meta 内向量），
///   另一个照常更新并落盘，返回 `Ok`（旧缓存也没有时返回 `Err`）；
/// * 成功时 `updated_at = now_unix()`，`sources` 记录实际成功的 URL。
pub async fn update_trackers(client: &reqwest::Client, dir: &Path) -> Result<TrackerSet> {
    let best_res = fetch_tracker_list(client, &TRACKER_BEST_URLS).await;
    let all_res = fetch_tracker_list(client, &TRACKER_ALL_URLS).await;

    if let (Err(best_err), Err(all_err)) = (&best_res, &all_res) {
        return Err(Error::other(format!(
            "更新 tracker 列表失败：best 与 all 均抓取失败（best：{best_err}；all：{all_err}）"
        )));
    }

    let old = load_cached_set(dir);
    let mut sources: Vec<String> = Vec::with_capacity(2);

    let best = match best_res {
        Ok((lines, source)) => {
            sources.push(source);
            lines
        }
        Err(err) => {
            if old.best.is_empty() {
                return Err(Error::other(format!(
                    "更新 tracker 列表失败：best 抓取失败（{err}）且本地没有旧缓存"
                )));
            }
            wp_core::log_warn!("tracker", "抓取 best tracker 列表失败，保留旧缓存：{}", err);
            old.best.clone()
        }
    };
    let all = match all_res {
        Ok((lines, source)) => {
            sources.push(source);
            lines
        }
        Err(err) => {
            if old.all.is_empty() {
                return Err(Error::other(format!(
                    "更新 tracker 列表失败：all 抓取失败（{err}）且本地没有旧缓存"
                )));
            }
            wp_core::log_warn!("tracker", "抓取 all tracker 列表失败，保留旧缓存：{}", err);
            old.all.clone()
        }
    };

    let set = TrackerSet {
        best,
        all,
        updated_at: now_unix(),
        sources,
    };
    write_tracker_cache(dir, &set)?;
    Ok(set)
}

/// 确保缓存目录里有可用的 tracker 列表，尽量不联网：
///
/// 1. `meta.json` 的 `updated_at` 在 `max_age_secs` 内且缓存非空 → 直接返回本地缓存
///    （`max_age_secs == 0` 视为已过期，强制尝试更新）；
/// 2. 否则调用 [`update_trackers`]；
/// 3. 更新失败但本地缓存非空 → `log_warn!` 后返回 stale 缓存（`updated_at` 保持旧值）；
/// 4. 更新失败且本地没有任何缓存 → 返回 `Err`。
pub async fn ensure_trackers(
    client: &reqwest::Client,
    dir: &Path,
    max_age_secs: u64,
) -> Result<TrackerSet> {
    if let Some(meta) = read_tracker_meta(dir) {
        if tracker_cache_fresh(&meta, now_unix(), max_age_secs) {
            let cached = load_cached_set(dir);
            if !cached.best.is_empty() || !cached.all.is_empty() {
                return Ok(cached);
            }
        }
    }

    match update_trackers(client, dir).await {
        Ok(set) => Ok(set),
        Err(err) => {
            let stale = load_cached_set(dir);
            if stale.best.is_empty() && stale.all.is_empty() {
                return Err(Error::other(format!(
                    "更新 tracker 列表失败且本地没有可用缓存：{err}"
                )));
            }
            wp_core::log_warn!(
                "tracker",
                "更新 tracker 列表失败，沿用本地 stale 缓存（updated_at={}）：{}",
                stale.updated_at,
                err
            );
            Ok(stale)
        }
    }
}

// ───────────────────────────── 单元测试（全部离线） ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 测试用临时目录：位于系统临时目录下，Drop 时递归删除。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
            let name = format!(
                "wp-transfer-legal-{tag}-{}-{nanos}-{seq}",
                std::process::id()
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).expect("创建测试临时目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sha256_stream(data: &[u8], chunk: usize) -> String {
        let mut h = Sha256::new();
        for part in data.chunks(chunk.max(1)) {
            h.update(part);
        }
        hex_encode(&h.finalize())
    }

    fn md5_stream(data: &[u8], chunk: usize) -> String {
        let mut h = Md5::new();
        for part in data.chunks(chunk.max(1)) {
            h.update(part);
        }
        hex_encode(&h.finalize())
    }

    // ───────────── parse / load ─────────────

    #[test]
    fn parse_tracker_lines_filters_comments_schemes_and_dedupes() {
        let text = "\u{feff}# 顶部注释\n\n  udp://tracker.example.com:80/announce  \n\
https://tracker.example.com/announce\n\
http://a.example/announce # 行内注释\n\
ws://ws.example/announce\n\
wss://wss.example/announce\n\
ftp://bad.example/announce\n\
magnet:?xt=urn:btih:abcdef\n\
http://\n\
http:///no-host\n\
not a url\n\
  # 缩进注释\n\
http://a.example/announce\n\
udp://tracker.example.com:80/announce\n\
HTTP://UPPER.example/announce\n\
wss://frag.example/announce#frag\n";

        let got = parse_tracker_lines(text);
        assert_eq!(
            got,
            vec![
                "udp://tracker.example.com:80/announce".to_string(),
                "https://tracker.example.com/announce".to_string(),
                "http://a.example/announce".to_string(),
                "ws://ws.example/announce".to_string(),
                "wss://wss.example/announce".to_string(),
                "HTTP://UPPER.example/announce".to_string(),
                "wss://frag.example/announce#frag".to_string(),
            ]
        );
        assert!(parse_tracker_lines("").is_empty());
        assert!(parse_tracker_lines("  \n\t\n# only comments\n   # x\n").is_empty());
        assert!(parse_tracker_lines("ftp://x\nmagnet:?xt=1\nwss://\nws:///\n").is_empty());
    }

    #[test]
    fn load_trackers_reads_files_with_empty_fallback() {
        let tmp = TempDir::new("load-trackers");
        let (best_path, all_path) = tracker_files(tmp.path());
        assert_eq!(best_path, tmp.join("best.txt"));
        assert_eq!(all_path, tmp.join("all.txt"));

        // 空目录：两个模式都是空。
        assert!(load_trackers(tmp.path(), "all").is_empty());
        assert!(load_trackers(tmp.path(), "best").is_empty());

        // 只有 all.txt：best 模式回退到 all（并去重 / 过滤）。
        fs::write(
            &all_path,
            "# all\nudp://a.example:80/announce\nudp://a.example:80/announce\nws://b.example/announce\n",
        )
        .unwrap();
        assert_eq!(
            load_trackers(tmp.path(), "all"),
            vec![
                "udp://a.example:80/announce".to_string(),
                "ws://b.example/announce".to_string()
            ]
        );
        assert_eq!(load_trackers(tmp.path(), "best"), load_trackers(tmp.path(), "all"));

        // all.txt 只有注释（解析为空）→ all 模式回退 best.txt。
        fs::write(&all_path, "  \n# no trackers\nftp://bad\n").unwrap();
        fs::write(&best_path, "https://best.example/announce\n").unwrap();
        assert_eq!(
            load_trackers(tmp.path(), "all"),
            vec!["https://best.example/announce".to_string()]
        );
        assert_eq!(
            load_trackers(tmp.path(), "best"),
            vec!["https://best.example/announce".to_string()]
        );

        // 两个文件都有有效内容：各自返回自己的（all 不再回退）。
        fs::write(&all_path, "udp://all.example:80/announce\n").unwrap();
        assert_eq!(
            load_trackers(tmp.path(), "all"),
            vec!["udp://all.example:80/announce".to_string()]
        );
        assert_eq!(
            load_trackers(tmp.path(), "best"),
            vec!["https://best.example/announce".to_string()]
        );
        // 大小写 / 两端空白不敏感；未知模式按 best。
        assert_eq!(
            load_trackers(tmp.path(), " ALL "),
            vec!["udp://all.example:80/announce".to_string()]
        );
        assert_eq!(
            load_trackers(tmp.path(), "whatever"),
            vec!["https://best.example/announce".to_string()]
        );
    }

    #[test]
    fn tracker_cache_files_meta_and_freshness() {
        let tmp = TempDir::new("tracker-cache");
        let set = TrackerSet {
            best: vec!["udp://best.example:80/announce".to_string()],
            all: vec![
                "udp://best.example:80/announce".to_string(),
                "wss://all.example/announce".to_string(),
            ],
            updated_at: 1_700_000_000,
            sources: vec![
                DEFAULT_BEST_URL.to_string(),
                FALLBACK_ALL_URL.to_string(),
            ],
        };
        write_tracker_cache(tmp.path(), &set).unwrap();

        // meta.json 含 best/all/updated_at/sources 全部字段。
        let meta_text = fs::read_to_string(tmp.join("meta.json")).unwrap();
        let meta_json: serde_json::Value = serde_json::from_str(&meta_text).unwrap();
        for key in ["best", "all", "updated_at", "sources"] {
            assert!(meta_json.get(key).is_some(), "meta.json 缺少字段 {key}");
        }
        assert_eq!(meta_json["updated_at"], serde_json::json!(1_700_000_000));
        assert_eq!(read_tracker_meta(tmp.path()).unwrap(), set);

        // 落盘后再读回：load_trackers 与 load_cached_set 都一致。
        assert_eq!(load_trackers(tmp.path(), "best"), set.best);
        assert_eq!(load_trackers(tmp.path(), "all"), set.all);
        assert_eq!(load_cached_set(tmp.path()), set);

        // 列表文件被误删但 meta 仍在：退回 meta 内嵌向量。
        fs::remove_file(tmp.join("best.txt")).unwrap();
        fs::remove_file(tmp.join("all.txt")).unwrap();
        let from_meta = load_cached_set(tmp.path());
        assert_eq!(from_meta.best, set.best);
        assert_eq!(from_meta.all, set.all);
        assert_eq!(from_meta.updated_at, set.updated_at);
        assert_eq!(from_meta.sources, set.sources);

        // 无任何缓存：空集合、updated_at = 0。
        let empty_tmp = TempDir::new("tracker-cache-empty");
        let empty = load_cached_set(empty_tmp.path());
        assert!(empty.best.is_empty() && empty.all.is_empty());
        assert_eq!(empty.updated_at, 0);
        assert!(read_tracker_meta(empty_tmp.path()).is_none());

        // 过期判定（纯函数，不联网）。
        let now = 1_700_000_000i64;
        let mk = |updated_at: i64| TrackerSet {
            updated_at,
            ..TrackerSet::default()
        };
        assert!(tracker_cache_fresh(&mk(now - 10), now, 60));
        assert!(tracker_cache_fresh(&mk(now - 59), now, 60));
        assert!(!tracker_cache_fresh(&mk(now - 60), now, 60));
        assert!(!tracker_cache_fresh(&mk(now), now, 0));
        assert!(tracker_cache_fresh(&mk(now + 5), now, 60));
        assert!(!tracker_cache_fresh(&mk(now + 5), now, 0));
    }

    // ───────────── 哈希基本向量 ─────────────

    #[test]
    fn hash_primitives_match_known_vectors() {
        // 空输入。
        assert_eq!(
            sha256_stream(b"", 1),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(md5_stream(b"", 1), "d41d8cd98f00b204e9800998ecf8427e");

        // "abc"。
        assert_eq!(
            sha256_stream(b"abc", 1),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(md5_stream(b"abc", 2), "900150983cd24fb0d6963f7d28e17f72");

        // 经典 56 字节两分块向量（RFC 1321 / FIPS 180-4 示例）。
        let two_block = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(two_block.len(), 56);
        assert_eq!(
            sha256_stream(two_block, 5),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(md5_stream(two_block, 5), "8215ef0796a20bcaaae116d3876c664a");

        // 跨块 / 填充边界：55、56、64、1000 字节。
        let cases: [(usize, &str, &str); 4] = [
            (
                55,
                "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
                "ef1772b6dff9a122358552954ad0df65",
            ),
            (
                56,
                "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
                "3b0c8ac703f828b04c6c197006d17218",
            ),
            (
                64,
                "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
                "014842d480b571495a4a0363793f7367",
            ),
            (
                1000,
                "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3",
                "cabe45dcc9ae5b66ba86600cca6b8ba8",
            ),
        ];
        for (len, sha, md5) in cases {
            let data = vec![b'a'; len];
            for chunk in [1usize, 7, 64, 1000] {
                assert_eq!(sha256_stream(&data, chunk), sha, "SHA-256 长度 {len} 分块 {chunk}");
                assert_eq!(md5_stream(&data, chunk), md5, "MD5 长度 {len} 分块 {chunk}");
            }
        }

        // 经典 "a" × 1,000,000（多块 + 跨 update 调用）。
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_stream(&million, 997),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        assert_eq!(md5_stream(&million, 997), "7707d6ae4e027c70eea2a935c2296f21");
    }

    // ───────────── 快速指纹采样 ─────────────

    #[test]
    fn quick_regions_cover_head_samples_and_tail() {
        assert_eq!(
            quick_regions(0),
            vec![(0, 0), (0, 0), (0, 0), (0, 0), (0, 0)]
        );
        assert_eq!(
            quick_regions(100),
            vec![(0, 100), (25, 75), (50, 50), (75, 25), (0, 100)]
        );

        let sample = 64 * 1024usize;
        let size = 4 * MIB + MIB / 2;
        assert_eq!(
            quick_regions(size),
            vec![
                (0, MIB as usize),
                (size * 25 / 100, sample),
                (size * 50 / 100, sample),
                (size * 75 / 100, sample),
                (size - MIB, MIB as usize),
            ]
        );

        // 2 MiB：头尾刚好不重叠；再小则头尾/采样重叠，但区间规则不变。
        let size = 2 * MIB;
        assert_eq!(
            quick_regions(size),
            vec![
                (0, MIB as usize),
                (MIB / 2, sample),
                (MIB, sample),
                (MIB + MIB / 2, sample),
                (MIB, MIB as usize),
            ]
        );
    }

    // ───────────── fingerprint_file / verify_sha256 ─────────────

    #[test]
    fn fingerprint_file_known_bytes_and_verify() {
        let tmp = TempDir::new("fingerprint");
        let path = tmp.join("abc.bin");
        fs::write(&path, b"abc").unwrap();

        let fp = fingerprint_file(&path).unwrap();
        assert_eq!(
            fp,
            ContentFingerprint {
                size: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
                    .to_string(),
                md5: "900150983cd24fb0d6963f7d28e17f72".to_string(),
                // 3 字节文件：头 + 25% + 50% + 75% + 尾 五段拼接后的 SHA-256。
                quick_sha256:
                    "4a8537624b92582dd05cd9c0e3032e569af7f38f87de50d30bdb4391cba06c6d"
                        .to_string(),
            }
        );

        // 空文件：三个哈希都是空输入的哈希；size = 0。
        let empty_path = tmp.join("empty.bin");
        fs::write(&empty_path, b"").unwrap();
        let empty = fingerprint_file(&empty_path).unwrap();
        assert_eq!(empty.size, 0);
        assert_eq!(
            empty.sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(empty.md5, "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(empty.quick_sha256, empty.sha256);

        // 不存在的路径要报错，而不是返回空指纹。
        let err = fingerprint_file(&tmp.join("missing.bin")).unwrap_err();
        assert!(err.to_string().contains("读取文件信息失败"), "{err}");

        // verify：大小写不敏感 + 两端空白通过。
        let ok = verify_sha256(
            &path,
            "  BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  ",
        )
        .unwrap();
        assert_eq!(ok, fp);
        let ok = verify_sha256(&path, &fp.sha256).unwrap();
        assert_eq!(ok, fp);

        // verify：不一致 → Err 且错误信息含「内容校验失败」。
        let wrong = "0".repeat(64);
        let err = verify_sha256(&path, &wrong).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("内容校验失败"), "错误信息应含「内容校验失败」：{msg}");
        assert!(msg.contains(&wrong), "错误信息应含期望值：{msg}");
        assert!(msg.contains(&fp.sha256), "错误信息应含实际值：{msg}");

        // 空期望值也不通过。
        let err = verify_sha256(&path, "   ").unwrap_err();
        assert!(err.to_string().contains("内容校验失败"), "{err}");
    }

    #[test]
    fn fingerprint_file_handles_multi_buffer_and_quick_regions() {
        let tmp = TempDir::new("fingerprint-large");
        let path = tmp.join("pattern-4.5mib.bin");

        // 4.5 MiB 非周期序列：i * 31 + 7 (mod 251)。超过 4 MiB 读缓冲，需要两轮读取；
        // 头 / 25% / 50% / 75% / 尾 五段互不重叠，能真正检验采样偏移。
        let size: u32 = 4_718_592;
        let data: Vec<u8> = (0..size)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(7)) % 251) as u8)
            .collect();
        fs::write(&path, &data).unwrap();

        let before = now_unix();
        let fp = fingerprint_file(&path).unwrap();
        let after = now_unix();
        assert!(after >= before);

        assert_eq!(fp.size, size as u64);
        assert_eq!(
            fp.sha256,
            "cd306c95c6941f720ed101c13a1489db8504dc645d84b09ac3ce5a747b7dec8b"
        );
        assert_eq!(fp.md5, "6a37d518bcb24be53088cbfe7ef36aa6");
        assert_eq!(
            fp.quick_sha256,
            "c9d4c9fb1e88e816dc36a9f3eaed321dd7710b4e8b86fad3fb2a06b35e8d90cf"
        );
        assert_ne!(fp.quick_sha256, fp.sha256, "大文件 quick 不应等于整文件 sha256");

        // verify 对这个大文件同样有效。
        assert_eq!(verify_sha256(&path, &fp.sha256).unwrap(), fp);
        assert!(verify_sha256(&path, &fp.quick_sha256).is_err());
    }

    // ───────────── sidecar / 内容索引 ─────────────

    #[test]
    fn sidecar_and_content_index_roundtrip_in_temp_dir() {
        let tmp = TempDir::new("sidecar-index");
        let media = tmp.join("a.mp4");
        fs::write(&media, b"abc").unwrap();
        let fp = fingerprint_file(&media).unwrap();

        // 路径规则：<file>.wpmeta.json。
        assert_eq!(sidecar_path(&media), tmp.join("a.mp4.wpmeta.json"));
        assert_eq!(
            sidecar_path(Path::new("a.mp4")),
            PathBuf::from("a.mp4.wpmeta.json")
        );

        // 写侧车：返回路径、JSON 展平字段 + path / source / verified_at。
        let before = now_unix();
        let sidecar = write_sidecar(&media, &fp, "unit-test").unwrap();
        let after = now_unix();
        assert_eq!(sidecar, sidecar_path(&media));
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(v["size"], serde_json::json!(3));
        assert_eq!(v["sha256"], serde_json::json!(fp.sha256));
        assert_eq!(v["md5"], serde_json::json!(fp.md5));
        assert_eq!(v["quick_sha256"], serde_json::json!(fp.quick_sha256));
        assert_eq!(v["path"], serde_json::json!(media.to_string_lossy()));
        assert_eq!(v["source"], serde_json::json!("unit-test"));
        let verified_at = v["verified_at"].as_i64().expect("verified_at 应为整数 Unix 秒");
        assert!(
            verified_at >= before && verified_at <= after,
            "verified_at {verified_at} 应落在 [{before}, {after}]"
        );
        assert!(v.get("fingerprint").is_none(), "指纹字段应展平，不应嵌套 fingerprint");
        assert_eq!(
            v.as_object().map(|m| m.len()),
            Some(7),
            "侧车应恰好有 7 个字段"
        );

        // 索引：自动创建不存在的多级父目录。
        let index = tmp.join("index").join("nested").join("content-index.jsonl");
        let local = tmp.join("local-copy.mp4");
        fs::write(&local, b"abc").unwrap();
        append_content_index(&index, &fp, &local, "unit-test").unwrap();

        // 同一 sha256 + 同一 path 再追加（即使 source 不同）应跳过。
        append_content_index(&index, &fp, &local, "another-source").unwrap();
        let text = fs::read_to_string(&index).unwrap();
        assert_eq!(text.lines().count(), 1, "同 sha256 + 同 path 应去重");
        assert!(text.ends_with('\n'));

        let entry: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(entry["sha256"], serde_json::json!(fp.sha256));
        assert_eq!(entry["md5"], serde_json::json!(fp.md5));
        assert_eq!(entry["quick_sha256"], serde_json::json!(fp.quick_sha256));
        assert_eq!(entry["size"], serde_json::json!(3));
        assert_eq!(entry["path"], serde_json::json!(local.to_string_lossy()));
        assert_eq!(entry["source"], serde_json::json!("unit-test"));
        assert!(entry["verified_at"].as_i64().is_some());
        assert_eq!(
            entry.as_object().map(|m| m.len()),
            Some(7),
            "索引行应恰好有 7 个字段"
        );

        // 同一 sha256 但不同 path：应追加第二行。
        let local2 = tmp.join("another-copy.mp4");
        fs::write(&local2, b"abc").unwrap();
        append_content_index(&index, &fp, &local2, "second-source").unwrap();
        let text = fs::read_to_string(&index).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "不同 path 应各占一行");
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["sha256"], serde_json::json!(fp.sha256));
        assert_eq!(second["path"], serde_json::json!(local2.to_string_lossy()));
        assert_eq!(second["source"], serde_json::json!("second-source"));

        // 已有文件末尾缺换行：追加前先补换行，两条记录都仍是合法 JSON。
        let odd = tmp.join("odd.jsonl");
        fs::write(
            &odd,
            "{\"sha256\":\"deadbeef\",\"md5\":\"x\",\"quick_sha256\":\"y\",\"size\":1,\"path\":\"z\",\"source\":\"s\",\"verified_at\":1}",
        )
        .unwrap();
        append_content_index(&odd, &fp, &local2, "fix-newline").unwrap();
        let odd_text = fs::read_to_string(&odd).unwrap();
        let odd_lines: Vec<&str> = odd_text.lines().collect();
        assert_eq!(odd_lines.len(), 2);
        for line in &odd_lines {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap_or_else(|e| panic!("索引行不是合法 JSON：{line} / {e}"));
        }
        assert_eq!(odd_lines[1], lines[1].replacen("second-source", "fix-newline", 1));

        // 损坏行不影响追加，也不影响合法行的去重。
        let dirty = tmp.join("dirty.jsonl");
        fs::write(&dirty, "not-json\n").unwrap();
        append_content_index(&dirty, &fp, &local, "unit-test").unwrap();
        append_content_index(&dirty, &fp, &local, "unit-test").unwrap();
        let dirty_text = fs::read_to_string(&dirty).unwrap();
        assert_eq!(dirty_text.lines().count(), 2);
        assert_eq!(dirty_text.lines().next(), Some("not-json"));
        let appended: serde_json::Value =
            serde_json::from_str(dirty_text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(appended["sha256"], serde_json::json!(fp.sha256));
    }
}
