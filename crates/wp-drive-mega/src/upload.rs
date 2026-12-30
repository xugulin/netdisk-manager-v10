//! Mega 上传：`a:"u"` 取上传地址 → POST 密文 → `a:"p"` 落节点。
//!
//! 逆向事实（真机验证）：
//! * `{"a":"u","s":<字节数>,"t":<父目录 handle>}` → `{p: 上传 URL}`；
//! * 把 AES-CTR 密文 POST 到 `p`（`Content-Type: application/octet-stream`）→ 响应纯文本
//!   **36 字节上传 handle**（如 `fakeUploadHandle…`）；
//! * 再发 `{"v":3,"a":"p","t":<父目录>,"n":[{"t":0,"h":<上传 handle>,"a":<属性>,
//!   "k":<主密钥包装的文件密钥>}],"i":<毫秒时间戳>}` 建成节点（响应 `[[]]`，需刷新树确认）。
//! * 加密：随机 6 word 上传密钥 `k0..k5`；AES-CTR 密钥 = `k0..k3`，nonce = `k4||k5`；
//!   每 1MB 明文算一块 CBC-MAC（初始状态 `nonce||nonce`，逐块 `S=AES(key, P^S)`），
//!   经 `condenseMacs` 得到 `m0..m3`；文件密钥（8 word）=
//!   `[k0^k4, k1^k5, k2^m0^m1, k3^m2^m3, k4, k5, m0^m1, m2^m3]`。
//!   这样网页端/官方客户端下载时能通过完整性 MAC 校验（`key[6]/key[7]`）。
//! * 属性 `a` 与文件密钥同源：AES-CBC(zero IV)，key = 文件密钥 XOR 半密钥 = `k0..k3`。

use crate::crypto;
use crate::files;
use crate::MegaDrive;
use bytes::Bytes;
use futures_util::stream;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;
use wp_core::model::{ProgressFn, RemoteEntry, UploadOptions};
use wp_core::{Error, Result};

const CHUNK: usize = 0x100000; // 1 MiB，与网页端 MAC 分块一致

struct UploadState {
    file: tokio::fs::File,
    key_words: [u32; 6],
    ctr: crypto::CtrState,
    macs: Arc<Mutex<Vec<[u32; 4]>>>,
    progress: Arc<Mutex<ProgressFn>>,
    done: u64,
    total: u64,
}

fn io_err(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, msg.into())
}

/// 流式上传并落节点。
pub async fn upload(
    drive: &MegaDrive,
    local: &std::path::Path,
    remote_dir: &str,
    opts: &UploadOptions,
    progress: ProgressFn,
) -> Result<RemoteEntry> {
    let meta = tokio::fs::metadata(local)
        .await
        .map_err(|e| Error::other(format!("读取本地文件失败 {}：{e}", local.display())))?;
    if !meta.is_file() {
        return Err(Error::other(format!(
            "不是普通文件，无法上传：{}",
            local.display()
        )));
    }
    let size = meta.len();
    let file_name = opts
        .rename_to
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .filter(|s| !s.trim().is_empty())
        })
        .ok_or_else(|| Error::other("无法确定上传文件名"))?;
    let file_name = file_name.trim().to_string();
    files::validate_name(&file_name)?;
    let dir = files::ensure_dir(drive, remote_dir).await?;
    let dir_handle = dir.id.clone();
    let master = drive.api.snapshot().master_key;

    // 随机 6 word 上传密钥
    use rand::RngCore;
    let mut rnd = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut rnd);
    let words = crypto::a32_from_bytes(&rnd);
    let mut key_words = [0u32; 6];
    key_words.copy_from_slice(&words[..6]);
    let mut key = [0u8; 16];
    for i in 0..4 {
        key[i * 4..i * 4 + 4].copy_from_slice(&key_words[i].to_be_bytes());
    }
    let mut nonce = [0u8; 8];
    nonce[..4].copy_from_slice(&key_words[4].to_be_bytes());
    nonce[4..].copy_from_slice(&key_words[5].to_be_bytes());

    // 1) 申请上传地址
    let up = drive
        .api
        .request(json!({"a": "u", "s": size, "t": dir_handle}))
        .await
        .map_err(|e| Error::other(format!("Mega 申请上传地址失败：{e}")))?;
    let url = up
        .get("p")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if url.is_empty() {
        return Err(Error::server(
            0,
            format!(
                "Mega 未返回上传地址：{}",
                crate::api::snippet(&up.to_string())
            ),
        ));
    }

    // 2) POST 密文（流式：读 1MB → MAC → CTR → 发送）
    let cancelled = Arc::new(AtomicBool::new(false));
    let macs_shared: Arc<Mutex<Vec<[u32; 4]>>> = Arc::new(Mutex::new(Vec::new()));
    let progress_slot: Arc<Mutex<ProgressFn>> = Arc::new(Mutex::new(progress));
    let upload_handle: String;
    if size == 0 {
        {
            let mut p = progress_slot.lock().unwrap_or_else(|e| e.into_inner());
            p(0, 0);
        }
        let resp = drive
            .http
            .post(&url)
            .header("Content-Type", "application/octet-stream")
            .header("User-Agent", crate::api::API_UA)
            .body(Vec::<u8>::new())
            .send()
            .await
            .map_err(|e| Error::network(format!("Mega 上传失败：{e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(Error::server(
                status.as_u16() as i64,
                format!(
                    "Mega 上传返回 HTTP {}：{}",
                    status.as_u16(),
                    crate::api::snippet(&text)
                ),
            ));
        }
        upload_handle = text.trim().to_string();
    } else {
        let ctr = crypto::CtrState::new(&key, &nonce, 0).map_err(Error::other)?;
        let file = tokio::fs::File::open(local)
            .await
            .map_err(|e| Error::other(format!("打开本地文件失败：{e}")))?;
        let state = UploadState {
            file,
            key_words,
            ctr,
            macs: macs_shared.clone(),
            progress: progress_slot.clone(),
            done: 0,
            total: size,
        };
        let cancelled_stream = cancelled.clone();
        let stream = stream::unfold(state, move |mut st| {
            let cancelled = cancelled_stream.clone();
            async move {
                let mut buf = vec![0u8; CHUNK];
                let mut filled = 0usize;
                while filled < CHUNK {
                    match st.file.read(&mut buf[filled..]).await {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) => {
                            return Some((
                                Err(io_err(format!("读取本地文件失败：{e}"))),
                                st,
                            ))
                        }
                    }
                }
                if filled == 0 {
                    return None;
                }
                buf.truncate(filled);
                // MAC 用明文（末块在 chunk_mac 内补零）
                let mac = crypto::chunk_mac(&st.key_words, &buf);
                st.macs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(mac);
                st.ctr.apply(&mut buf);
                st.done += filled as u64;
                let keep = {
                    let mut p = st.progress.lock().unwrap_or_else(|e| e.into_inner());
                    p(st.done, st.total)
                };
                if !keep {
                    cancelled.store(true, Ordering::SeqCst);
                    return Some((Err(io_err("mega:upload-cancelled")), st));
                }
                Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), st))
            }
        });
        let body = reqwest::Body::wrap_stream(stream);
        let resp = drive
            .http
            .post(&url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", size.to_string())
            .header("User-Agent", crate::api::API_UA)
            .body(body)
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(Error::Canceled("上传已取消".into()));
                }
                return Err(Error::network(format!("Mega 上传失败：{e}")));
            }
        };
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            if cancelled.load(Ordering::SeqCst) {
                return Err(Error::Canceled("上传已取消".into()));
            }
            return Err(Error::server(
                status.as_u16() as i64,
                format!(
                    "Mega 上传返回 HTTP {}：{}",
                    status.as_u16(),
                    crate::api::snippet(&text)
                ),
            ));
        }
        if cancelled.load(Ordering::SeqCst) {
            return Err(Error::Canceled("上传已取消".into()));
        }
        upload_handle = text.trim().to_string();
        if upload_handle.is_empty() {
            return Err(Error::server(0, "Mega 上传成功但未返回上传 handle"));
        }
    }
    let macs: Vec<[u32; 4]> = macs_shared.lock().unwrap_or_else(|e| e.into_inner()).clone();

    // 3) 组装文件密钥、属性并落节点
    let filekey_words = crypto::upload_file_key_words(&key_words, &macs);
    let filekey = crypto::a32_to_bytes(&filekey_words);
    let attr = crypto::encrypt_attr(&file_name, &filekey).map_err(Error::other)?;
    let wrapped = crypto::wrap_node_key(&master, &filekey).map_err(Error::other)?;
    let now_ms = chrono::Utc::now().timestamp_millis().to_string();
    let req = json!({
        "v": 3,
        "a": "p",
        "t": dir_handle,
        "n": [{"t": 0, "h": upload_handle, "a": attr, "k": wrapped}],
        "i": now_ms,
    });
    drive
        .api
        .request(req)
        .await
        .map_err(|e| Error::other(format!("Mega 上传落节点失败：{e}")))?;

    // 4) 刷新树并定位新节点（响应不含 handle；按目录 + 名称匹配，取最新时间）
    files::invalidate(drive);
    let locate = |tree: &files::Tree| -> Option<String> {
        let mut found: Option<String> = None;
        if let Some(cs) = tree.children.get(&dir_handle) {
            for h in cs {
                if let Some(n) = tree.nodes.get(h) {
                    if n.name == file_name && !n.is_dir() {
                        match &found {
                            Some(prev) => {
                                let prev_ts = tree.nodes.get(prev).and_then(|x| x.ts).unwrap_or(0);
                                if n.ts.unwrap_or(0) >= prev_ts {
                                    found = Some(h.clone());
                                }
                            }
                            None => found = Some(h.clone()),
                        }
                    }
                }
            }
        }
        found
    };
    let mut found: Option<String> = None;
    let mut tree = files::refresh(drive).await?;
    for attempt in 0..10 {
        found = locate(&tree);
        if found.is_some() {
            break;
        }
        if attempt == 9 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tree = files::refresh(drive).await?;
    }
    let h = found.ok_or_else(|| {
        Error::other(format!(
            "Mega 上传完成但未在目录 {} 中找到节点「{}」",
            remote_dir, file_name
        ))
    })?;
    let entry = files::entry_for(&tree, &h)?;
    {
        let mut p = progress_slot.lock().unwrap_or_else(|e| e.into_inner());
        p(size, size);
    }
    Ok(entry)
}

/// 上传用的 6 word 随机密钥（供单测）。
#[allow(dead_code)]
pub fn random_upload_words() -> [u32; 6] {
    use rand::RngCore;
    let mut rnd = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut rnd);
    let w = crypto::a32_from_bytes(&rnd);
    let mut out = [0u32; 6];
    out.copy_from_slice(&w[..6]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_size_is_one_mib() {
        assert_eq!(CHUNK, 1024 * 1024);
        assert_eq!(CHUNK % 16, 0);
        assert_eq!(crate::crypto::a32_to_bytes(&[1]).len(), 4);
    }

    #[test]
    fn random_upload_words_shape() {
        let w = random_upload_words();
        let b = crypto::a32_to_bytes(&w);
        assert_eq!(b.len(), 24);
        assert_ne!(w, random_upload_words());
    }
}
