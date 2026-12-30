//! 微云上传用的流式 SHA1（可提取内部状态）。
//!
//! 微云 FTN 上传**不是**标准的「每块独立 SHA1」：它用一个连续的 SHA1 流，
//! 除最后一块外每块的 `sha` 取该块处理完后的**内部寄存器状态**（h0..h4，按 32 位小端序
//! 输出为 40 位 hex），最后一块取整个文件的标准 SHA1（大端、含 padding）。
//!
//! `check_sha` = 处理到最后一块末尾 `check_data` 之前时的内部状态；
//! `check_data` = 文件末尾 `check_block_size` 字节的 Base64，供服务端做
//! `SHA1(state=check_sha, data=check_data) == file_sha` 校验。
//!
//! 本实现与开源 `weiyun-sdk-go`（OpenList 在用）的 `GetSha1State` 逐字节对齐，
//! 测试向量由 Go `crypto/sha1` 参考实现生成。

use base64::Engine;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use wp_core::{Error, Result};

const H0: u32 = 0x6745_2301;
const H1: u32 = 0xEFCD_AB89;
const H2: u32 = 0x98BA_DCFE;
const H3: u32 = 0x1032_5476;
const H4: u32 = 0xC3D2_E1F0;

/// 微云上传分块大小（网页/Go SDK 均用 1 MiB；服务端按预上传里的 `block_size` 适配）。
pub(crate) const BLOCK_SIZE: u64 = 1024 * 1024;

/// `check_data` / `check_sha` 的固定取值规则里用到的步长。
const CHECK_ALIGN: u64 = 128;

/// 可提取中间状态的 SHA1。
#[derive(Clone)]
pub(crate) struct Sha1State {
    h: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha1State {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1State {
    pub(crate) fn new() -> Self {
        Self {
            h: [H0, H1, H2, H3, H4],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn process(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) =
            (self.h[0], self.h[1], self.h[2], self.h[3], self.h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.process(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.process(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    /// 内部状态（h0..h4 各按小端序 → 20 字节 → 40 位 hex）。
    ///
    /// 要求此时没有未处理的半块（所有调用点都是 64 字节对齐的：1 MiB、128 字节）。
    pub(crate) fn state_hex(&self) -> String {
        debug_assert_eq!(self.buf_len, 0, "状态提取要求 64 字节对齐");
        let mut bytes = [0u8; 20];
        for (i, word) in self.h.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        hex(&bytes)
    }

    /// 标准 SHA1（补齐 padding 后按大端输出），等价于 `sha1sum`。
    pub(crate) fn digest(&self) -> String {
        let mut c = self.clone();
        let bit_len = c.total_len.wrapping_mul(8);
        let mut pad = [0u8; 128];
        pad[0] = 0x80;
        let pad_len = if c.buf_len < 56 { 56 - c.buf_len } else { 120 - c.buf_len };
        let total = pad_len + 8;
        // 先把未处理的半块 + 0x80 一起喂进去
        let mut tail = Vec::with_capacity(total);
        tail.extend_from_slice(&c.buf[..c.buf_len]);
        tail.extend_from_slice(&pad[..pad_len]);
        tail.extend_from_slice(&bit_len.to_be_bytes());
        // 手动处理，避免改变 total_len
        let total_len_backup = c.total_len;
        c.buf_len = 0;
        c.update(&tail);
        c.total_len = total_len_backup;
        let mut bytes = [0u8; 20];
        for (i, word) in c.h.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        hex(&bytes)
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    s
}

/// 单个分块的描述（`block_info_list` 元素）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockInfo {
    pub sha: String,
    pub offset: u64,
    pub size: u64,
}

/// 预上传所需的全部哈希信息。
#[derive(Debug, Clone)]
pub(crate) struct UploadHashes {
    pub file_size: u64,
    pub file_sha: String,
    pub check_sha: String,
    pub check_data: String,
    pub blocks: Vec<BlockInfo>,
    pub block_size: u64,
}

/// 计算某文件的上传哈希信息（流式读取，不会整文件进内存）。
pub(crate) fn compute_file(path: &Path, block_size: u64) -> Result<UploadHashes> {
    let block_size = if block_size == 0 {
        BLOCK_SIZE
    } else {
        block_size
    };
    let size = std::fs::metadata(path)?.len();
    let mut f = std::fs::File::open(path)?;
    compute_reader(&mut f, size, block_size)
}

/// 对任意可读数据计算上传哈希信息（测试用）。
#[cfg(test)]
pub(crate) fn compute_bytes(data: &[u8], block_size: u64) -> UploadHashes {
    let block_size = if block_size == 0 {
        BLOCK_SIZE
    } else {
        block_size
    };
    let mut cursor = std::io::Cursor::new(data);
    compute_reader(&mut cursor, data.len() as u64, block_size)
        .expect("内存游标读取不会失败")
}

fn compute_reader<R: Read + Seek>(r: &mut R, size: u64, block_size: u64) -> Result<UploadHashes> {
    // 与 weiyun-sdk-go / 网页算法一致的分块与校验点计算
    let (last, check, before) = if size > 0 {
        let mut last = size % block_size;
        if last == 0 {
            last = block_size;
        }
        let mut check = last % CHECK_ALIGN;
        if check == 0 {
            check = CHECK_ALIGN;
        }
        (last, check, size - last)
    } else {
        (0u64, 0u64, 0u64)
    };
    r.seek(SeekFrom::Start(0))?;
    let mut h = Sha1State::new();
    let mut blocks: Vec<BlockInfo> = Vec::new();
    let mut off: u64 = 0;
    let bs = block_size as usize;
    let mut buf = vec![0u8; bs];
    while off < before {
        r.read_exact(&mut buf)
            .map_err(|e| Error::other(format!("读取待上传文件失败（偏移 {off}）：{e}")))?;
        h.update(&buf);
        blocks.push(BlockInfo {
            sha: h.state_hex(),
            offset: off,
            size: block_size,
        });
        off += block_size;
    }
    // 最后一块去掉 check 字节的部分
    let pre_len = (last.saturating_sub(check)) as usize;
    if pre_len > 0 {
        r.read_exact(&mut buf[..pre_len])
            .map_err(|e| Error::other(format!("读取待上传文件末尾失败：{e}")))?;
        h.update(&buf[..pre_len]);
    }
    let check_sha = h.state_hex();
    let check_len = check as usize;
    let mut tail = vec![0u8; check_len];
    if check_len > 0 {
        r.read_exact(&mut tail)
            .map_err(|e| Error::other(format!("读取待上传文件校验块失败：{e}")))?;
        h.update(&tail);
    }
    let check_data = base64::engine::general_purpose::STANDARD.encode(&tail);
    let file_sha = h.digest();
    blocks.push(BlockInfo {
        sha: file_sha.clone(),
        offset: before,
        size: last,
    });
    Ok(UploadHashes {
        file_size: size,
        file_sha,
        check_sha,
        check_data,
        blocks,
        block_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn sha1_known_vectors() {
        let mut h = Sha1State::new();
        h.update(b"abc");
        assert_eq!(h.digest(), "a9993e364706816aba3e25717850c26c9cd0d89d");

        let mut h = Sha1State::new();
        assert_eq!(h.digest(), "da39a3ee5e6b4b0d3255bfef95601890afd80709");

        // 100 个 'a'（跨 64 字节块边界）
        let mut h = Sha1State::new();
        h.update(&[b'a'; 100]);
        assert_eq!(h.digest(), "7f9000257a4918d7072655ea468540cdcbd42e0c");

        // 64 个 'a'
        let mut h = Sha1State::new();
        h.update(&[b'a'; 64]);
        assert_eq!(h.digest(), "0098ba824b5c16427bd7a1122a5a442a25ec644d");
    }

    #[test]
    fn state_hex_matches_go_reference() {
        // Go: 64 个 'a' 后的内部状态（小端 word 输出）
        let mut h = Sha1State::new();
        h.update(&[b'a'; 64]);
        assert_eq!(h.state_hex(), "eb6849da1f7c372e528f4e88eb4b5283bdbd4ee7");

        // Go: 1 MiB pattern 后的状态
        let data = pattern(1024 * 1024);
        let h = {
            let mut h = Sha1State::new();
            h.update(&data);
            h
        };
        assert_eq!(h.state_hex(), "463935c7eea4ca2705d0f481ecedb31f4d0f3a96");
        assert_eq!(h.state_hex().len(), 40);
    }

    #[test]
    fn state_hex_initial_value() {
        let h = Sha1State::new();
        assert_eq!(h.state_hex(), "0123456789abcdeffedcba9876543210f0e1d2c3");
    }

    #[test]
    fn small_file_block_info() {
        let r = compute_bytes(b"abc", BLOCK_SIZE);
        assert_eq!(r.file_size, 3);
        assert_eq!(r.file_sha, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(r.check_sha, "0123456789abcdeffedcba9876543210f0e1d2c3");
        assert_eq!(r.check_data, "YWJj");
        assert_eq!(r.blocks, vec![BlockInfo { sha: r.file_sha.clone(), offset: 0, size: 3 }]);
    }

    #[test]
    fn empty_file_block_info() {
        let r = compute_bytes(b"", BLOCK_SIZE);
        assert_eq!(r.file_size, 0);
        assert_eq!(r.file_sha, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(r.check_sha, "0123456789abcdeffedcba9876543210f0e1d2c3");
        assert_eq!(r.check_data, "");
        assert_eq!(r.blocks.len(), 1);
        assert_eq!(r.blocks[0].offset, 0);
        assert_eq!(r.blocks[0].size, 0);
        assert_eq!(r.blocks[0].sha, r.file_sha);
    }

    #[test]
    fn one_mib_plus_three_matches_go() {
        let data = pattern(1024 * 1024 + 3);
        let r = compute_bytes(&data, BLOCK_SIZE);
        assert_eq!(r.file_size, 1024 * 1024 + 3);
        assert_eq!(r.file_sha, "f1877fc75b687b904b3444014cb4d40cd260da47");
        assert_eq!(r.check_sha, "463935c7eea4ca2705d0f481ecedb31f4d0f3a96");
        assert_eq!(r.check_data, "lZaX");
        assert_eq!(r.blocks.len(), 2);
        assert_eq!(r.blocks[0].sha, "463935c7eea4ca2705d0f481ecedb31f4d0f3a96");
        assert_eq!(r.blocks[0].offset, 0);
        assert_eq!(r.blocks[0].size, 1024 * 1024);
        assert_eq!(r.blocks[1].sha, r.file_sha);
        assert_eq!(r.blocks[1].offset, 1024 * 1024);
        assert_eq!(r.blocks[1].size, 3);
    }

    #[test]
    fn exact_one_mib_block_matches_go() {
        let data = pattern(1024 * 1024);
        let r = compute_bytes(&data, BLOCK_SIZE);
        assert_eq!(r.file_size, 1024 * 1024);
        assert_eq!(r.file_sha, "c2fc4cb20f1301a6b0dd211c19e69a13925dbe40");
        assert_eq!(r.check_sha, "6f5dba5c20f6a3daa77314ed7acf465a2ae224a0");
        assert_eq!(
            r.check_data,
            "FRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5Q="
        );
        assert_eq!(r.blocks.len(), 1);
        assert_eq!(r.blocks[0].offset, 0);
        assert_eq!(r.blocks[0].size, 1024 * 1024);
        assert_eq!(r.blocks[0].sha, r.file_sha);
    }

    #[test]
    fn block_hashes_are_chained_states() {
        // 两个完整块：第 1 块 sha = 第 2 块处理前的状态；最后一块 = 文件 sha
        let data = pattern(2 * 1024 * 1024 + 7);
        let r = compute_bytes(&data, BLOCK_SIZE);
        assert_eq!(r.blocks.len(), 3);
        assert_eq!(r.blocks[0].size, 1024 * 1024);
        assert_eq!(r.blocks[1].size, 1024 * 1024);
        assert_eq!(r.blocks[2].size, 7);
        assert_eq!(r.blocks[2].sha, r.file_sha);
        // 非最后一块的 sha 不是标准 digest（是内部状态），且互不相同
        assert_ne!(r.blocks[0].sha, r.blocks[1].sha);
        assert_eq!(r.blocks[0].sha.len(), 40);
        assert!(r.blocks[0].sha.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn compute_file_matches_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "wp-weiyun-sha1-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("data.bin");
        let data = pattern(1024 * 1024 + 321);
        std::fs::write(&p, &data).unwrap();
        let a = compute_file(&p, BLOCK_SIZE).unwrap();
        let b = compute_bytes(&data, BLOCK_SIZE);
        assert_eq!(a.file_sha, b.file_sha);
        assert_eq!(a.check_sha, b.check_sha);
        assert_eq!(a.check_data, b.check_data);
        assert_eq!(a.blocks, b.blocks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn big_update_in_small_chunks_matches_one_shot() {
        // 分次 update 与一次 update 等价
        let data = pattern(200_000);
        let one = {
            let mut h = Sha1State::new();
            h.update(&data);
            h.digest()
        };
        let many = {
            let mut h = Sha1State::new();
            for chunk in data.chunks(137) {
                h.update(chunk);
            }
            h.digest()
        };
        assert_eq!(one, many);
    }

    #[test]
    fn block_size_override_is_honored() {
        // 自定义块大小（如 512 KiB）也能按同一规则工作
        let data = pattern(1024 * 1024 + 5);
        let r = compute_bytes(&data, 512 * 1024);
        assert_eq!(r.blocks.len(), 3);
        assert_eq!(r.blocks[0].size, 512 * 1024);
        assert_eq!(r.blocks[1].size, 512 * 1024);
        assert_eq!(r.blocks[2].size, 5);
        assert_eq!(r.blocks[2].sha, r.file_sha);
        assert_eq!(r.blocks[2].sha, compute_bytes(&data, BLOCK_SIZE).file_sha);
    }
}
