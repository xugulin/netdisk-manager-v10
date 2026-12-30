//! Mega 下载：`a:"g"` 取临时下载地址 → 流式拉取密文 → 本地 AES-CTR 解密落盘。
//!
//! 逆向事实（真机验证）：
//! * `{"a":"g","g":1,"n":"<handle>"}` → `{g: 下载 URL, s: 字节数, at: 属性, ...}`；
//!   下载 URL 指向 `*.userstorage.mega.co.nz/dl/...`，支持 `Range`（206），
//!   无需额外鉴权头，有效期约数分钟（过期需重新 `g`）。
//! * 下载内容是 **AES-CTR 密文**：密钥 = 节点文件密钥的 XOR 半密钥（16 字节），
//!   初始计数块 = `key[4]||key[5]`（8 字节 nonce）后接 8 字节大端计数器，按块 +1。
//!   因此控制台/播放器拿到的 URL 不是明文（`direct_link` 如实置为不支持）。
//! * 断点续传：只从 16 字节对齐处续传，CTR 计数器从 `offset/16` 开始，流式解密。
//! * 0 字节文件：不请求 `g`，直接创建空文件。

use crate::crypto::{self, CtrState};
use crate::files;
use crate::MegaDrive;
use serde_json::Value;
use std::io::SeekFrom;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn};
use wp_core::{Error, Result};

/// 取单文件临时下载地址（内部用；不作为明文直链暴露）。
pub async fn download_url(drive: &MegaDrive, handle: &str) -> Result<(String, u64)> {
    let resp = drive
        .api
        .request(serde_json::json!({"a": "g", "g": 1, "n": handle, "ssl": 1}))
        .await?;
    let url = resp
        .get("g")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let size = resp.get("s").and_then(Value::as_u64).unwrap_or(0);
    if url.is_empty() {
        if size == 0 {
            return Ok((String::new(), 0));
        }
        return Err(Error::server(
            0,
            format!(
                "Mega 未返回下载地址：{}",
                crate::api::snippet(&resp.to_string())
            ),
        ));
    }
    Ok((url, size))
}

/// `direct_link`：Mega 为端到端加密，下载 URL 返回的是密文，**不能**当作可播放/可直接
/// 下载的明文直链；按「不伪造」原则返回 Unsupported，由上层回退到 `download()`。
pub async fn direct_link(_drive: &MegaDrive, path: &str) -> Result<DirectLink> {
    Err(Error::unsupported(format!(
        "Mega 为客户端端到端加密（AES-CTR）：{path} 的下载地址返回的是密文，不能作为明文直链使用；请使用下载（会自动解密）"
    )))
}

/// 下载并解密单个文件到本地。
///
/// `opts.save_as` 语义与其它适配器一致：目录则拼文件名；否则为完整目标路径；
/// `None` 时使用调用方传入的 `local`。
pub async fn download(
    drive: &MegaDrive,
    remote: &str,
    local: &std::path::Path,
    opts: &DownloadOptions,
    mut progress: ProgressFn,
) -> Result<u64> {
    let tree = files::tree(drive, false).await?;
    let h = files::resolve_handle(&tree, remote)?;
    let n = tree
        .nodes
        .get(&h)
        .ok_or_else(|| Error::not_found(format!("Mega 节点不存在：{h}")))?;
    if n.is_dir() {
        return Err(Error::other("目录下载由传输引擎展开为逐文件任务"));
    }
    let raw_key = n
        .raw_key
        .clone()
        .ok_or_else(|| Error::other(format!("Mega：{} 的密钥未知，无法解密下载", n.name)))?;
    let (key, nonce) = crypto::content_key_nonce(&raw_key).map_err(Error::other)?;
    let size = n.size;
    let name = n.name.clone();
    let dest = match &opts.save_as {
        Some(p) if p.is_dir() => p.join(&name),
        Some(p) => p.clone(),
        None => local.to_path_buf(),
    };
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
    }
    if size == 0 {
        tokio::fs::write(&dest, b"").await?;
        let _ = progress(0, 0);
        return Ok(0);
    }
    let (url, remote_size) = download_url(drive, &h).await?;
    let total = if remote_size > 0 { remote_size } else { size };
    // 断点：已有本地长度对齐到 16 字节块
    let mut offset = 0u64;
    if opts.resume {
        if let Ok(meta) = tokio::fs::metadata(&dest).await {
            let have = meta.len();
            if have > 0 && have < total {
                offset = have - (have % 16);
            } else if have >= total {
                // 本地已完整：校验长度直接完成
                let _ = progress(total, total);
                return Ok(total);
            }
        }
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&dest)
        .await?;
    if offset > 0 {
        file.set_len(offset).await?;
        file.seek(SeekFrom::Start(offset)).await?;
    } else {
        file.set_len(0).await?;
        file.seek(SeekFrom::Start(0)).await?;
    }
    let mut req = drive
        .http
        .get(&url)
        .header("User-Agent", crate::api::API_UA);
    if offset > 0 {
        req = req.header("Range", format!("bytes={offset}-"));
    }
    let mut resp = req
        .send()
        .await
        .map_err(|e| Error::network(format!("Mega 下载请求失败：{e}")))?;
    let status = resp.status();
    if offset > 0 && status.as_u16() != 206 {
        // 服务端忽略了 Range：从 0 重来
        offset = 0;
        file.set_len(0).await?;
        file.seek(SeekFrom::Start(0)).await?;
    }
    if !(status.is_success() || status.as_u16() == 206) {
        return Err(Error::server(
            status.as_u16() as i64,
            format!("Mega 下载地址返回 HTTP {}", status.as_u16()),
        ));
    }
    let mut ctr = CtrState::new(&key, &nonce, offset / 16).map_err(Error::other)?;
    let mut done = offset;
    if !progress(done, total) {
        return Err(Error::Canceled("下载已取消".into()));
    }
    loop {
        let chunk = resp
            .chunk()
            .await
            .map_err(|e| Error::network(format!("Mega 下载流读取失败：{e}")))?;
        let Some(chunk) = chunk else { break };
        let mut data = chunk.to_vec();
        ctr.apply(&mut data);
        file.write_all(&data).await?;
        done += data.len() as u64;
        if !progress(done, total) {
            drop(file);
            return Err(Error::Canceled("下载已取消".into()));
        }
    }
    file.flush().await?;
    drop(file);
    let got = tokio::fs::metadata(&dest).await.map(|m| m.len()).unwrap_or(done);
    if got < total {
        return Err(Error::network(format!(
            "Mega 下载不完整：得到 {got} 字节，期望 {total} 字节（可重试以断点续传）"
        )));
    }
    let _ = progress(total, total);
    Ok(got)
}

/// 读取远端文件前 `n` 字节的明文（预览/校验用；按 16 字节 CTR 对齐处理）。
///
/// 内部使用，E2E 测试与文档验证用；不暴露给上层 UI。
#[allow(dead_code)]
pub async fn read_head(drive: &MegaDrive, path: &str, n: usize) -> Result<Vec<u8>> {
    let tree = files::tree(drive, false).await?;
    let h = files::resolve_handle(&tree, path)?;
    let node = tree
        .nodes
        .get(&h)
        .ok_or_else(|| Error::not_found(format!("Mega 节点不存在：{h}")))?;
    let raw_key = node
        .raw_key
        .clone()
        .ok_or_else(|| Error::other("密钥未知"))?;
    let (key, nonce) = crypto::content_key_nonce(&raw_key).map_err(Error::other)?;
    let (url, size) = download_url(drive, &h).await?;
    let want = (n as u64).min(size);
    if want == 0 {
        return Ok(Vec::new());
    }
    let resp = drive
        .http
        .get(&url)
        .header("Range", format!("bytes=0-{}", want - 1))
        .send()
        .await
        .map_err(|e| Error::network(format!("Mega 预览请求失败：{e}")))?;
    if !resp.status().is_success() {
        return Err(Error::server(
            resp.status().as_u16() as i64,
            "Mega 预览请求失败",
        ));
    }
    let mut data = resp
        .bytes()
        .await
        .map_err(|e| Error::network(format!("Mega 预览读取失败：{e}")))?
        .to_vec();
    ctr_xor_in_place(&key, &nonce, &mut data)?;
    Ok(data)
}

fn ctr_xor_in_place(key: &[u8], nonce: &[u8], data: &mut [u8]) -> Result<()> {
    let mut st = CtrState::new(key, nonce, 0).map_err(Error::other)?;
    st.apply(data);
    Ok(())
}

/// 断点续传偏移计算（纯函数，便于单测）：把已有长度对齐到 16 字节块。
pub fn resume_offset(have: u64, total: u64) -> u64 {
    if have == 0 || have >= total {
        return 0;
    }
    have - (have % 16)
}

/// 下载目标路径解析（纯函数）。
pub fn resolve_dest(
    save_as: Option<&std::path::Path>,
    local: &std::path::Path,
    file_name: &str,
) -> std::path::PathBuf {
    match save_as {
        Some(p) if p.is_dir() => p.join(file_name),
        Some(p) => p.to_path_buf(),
        None => local.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn resume_offsets_align_to_ctr_block() {
        assert_eq!(resume_offset(0, 1000), 0);
        assert_eq!(resume_offset(1, 1000), 0);
        assert_eq!(resume_offset(15, 1000), 0);
        assert_eq!(resume_offset(16, 1000), 16);
        assert_eq!(resume_offset(31, 1000), 16);
        assert_eq!(resume_offset(1000, 1000), 0);
        assert_eq!(resume_offset(2000, 1000), 0);
    }

    #[test]
    fn dest_resolution() {
        let local = PathBuf::from("/tmp/dl/auto.bin");
        assert_eq!(
            resolve_dest(None, &local, "a.pdf"),
            PathBuf::from("/tmp/dl/auto.bin")
        );
        assert_eq!(
            resolve_dest(Some(std::path::Path::new("/tmp")), &local, "a.pdf"),
            PathBuf::from("/tmp/a.pdf")
        );
        // 指定的目标路径不是已存在目录 → 当作完整路径
        let explicit = PathBuf::from("/tmp/not-exist-dir-xyz/out.bin");
        assert_eq!(
            resolve_dest(Some(explicit.as_path()), &local, "a.pdf"),
            explicit
        );
    }

    #[test]
    fn ctr_in_place_matches_streaming_helper() {
        let key = [5u8; 16];
        let nonce = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let data: Vec<u8> = (0..100u8).collect();
        let mut a = data.clone();
        ctr_xor_in_place(&key, &nonce, &mut a).unwrap();
        let b = crypto::ctr_xor(&key, &nonce, 0, &data).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, data);
    }
}
