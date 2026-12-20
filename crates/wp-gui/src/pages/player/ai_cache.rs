//! 在线视频 AI 字幕：复用播放器磁盘缓存 + 并行补齐缺失块 + 本地抽音轨。
//!
//! 为什么这样做：MP4 的音视频采样交错，ffmpeg 抽音轨必须顺序读完整个视频。直接从
//! 网盘代理流读，2.9GB 4K60 视频在弱网下要几十分钟，还会和播放抢带宽。
//! 但播放器自己播放时已经把大量数据写进了 `wp-stream` 的稀疏缓存文件
//! (`<缓存>/stream/*.data`，按完整文件布局写入)：
//! 1. 读取当前会话缓存快照；已经缓存的块直接复用（零网络）；
//! 2. 只有缺失的块用网盘直链 + HTTP Range 并行补齐（4MB/块，重试/退避）；
//!    —— 对已经播放过的视频通常只缺几块（本机 2.9GB 实测只缺 15 块 / 60MB）；
//! 3. 补齐后的稀疏 `.data` 就是完整可读的 MP4/MKV 等文件，直接本地 ffmpeg 抽
//!    16kHz 单声道 wav（纯磁盘，毫秒~秒级），再交 whisper 管线。
//!
//! 这样在线大视频 AI 字幕不再重复下载整部视频，也不会和正在播放的视频抢带宽。
//! 任意失败由调用方回退到原有「代理流整片 ffmpeg 抽取」路径。

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

use wp_drive::Drive;

use crate::app::Event;

const FILL_CONCURRENCY: usize = 8;

async fn fetch_range_once(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    start: u64,
    end: u64,
) -> Result<Vec<u8>, String> {
    let mut req = client
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
    for (k, v) in headers {
        if k.trim().is_empty() || k.eq_ignore_ascii_case("range") {
            continue;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Range 请求失败：{e}"))?;
    let status = resp.status();
    let expected = end - start + 1;
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("读取 Range 响应失败：{e}"))?;
        if body.len() as u64 != expected {
            return Err(format!(
                "Range 响应长度不符（期望 {expected}，实际 {}）",
                body.len()
            ));
        }
        return Ok(body.to_vec());
    }
    if status == reqwest::StatusCode::OK
        && resp.content_length().map(|n| n == expected).unwrap_or(false)
    {
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("读取响应失败：{e}"))?;
        if body.len() as u64 == expected {
            return Ok(body.to_vec());
        }
    }
    Err(format!(
        "Range 返回 {status}（bytes={start}-{end}）"
    ))
}

async fn fetch_range_retry(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    start: u64,
    end: u64,
) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for attempt in 0..5u64 {
        match fetch_range_once(client, url, headers, start, end).await {
            Ok(data) => return Ok(data),
            Err(e) => {
                last = e;
                tokio::time::sleep(Duration::from_millis(250 + attempt * 350)).await;
            }
        }
    }
    Err(last)
}

async fn extract_local_audio(
    ffmpeg: &str,
    input: &Path,
    wav: &Path,
) -> Result<(), String> {
    // 按文件头决定 demuxer，避免 `.data` 扩展名让 ffmpeg 误判。
    let mut head = [0u8; 12];
    if let Ok(mut f) = std::fs::File::open(input) {
        let _ = f.read_exact(&mut head);
    }
    let format = if &head[4..8] == b"ftyp" {
        Some("mp4")
    } else if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        Some("matroska")
    } else {
        None
    };
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-y")
        .arg("-loglevel")
        .arg("error");
    if let Some(fmt) = format {
        cmd.arg("-f").arg(fmt);
    }
    cmd.arg("-i")
        .arg(input)
        .arg("-vn")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg(wav);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = tokio::time::timeout(Duration::from_secs(1800), cmd.output())
        .await
        .map_err(|_| "本地播放缓存抽音轨超时（1800s）".to_string())?
        .map_err(|e| format!("启动 ffmpeg 抽音轨失败：{e}"))?;
    if !out.status.success() {
        let txt = String::from_utf8_lossy(&out.stderr);
        let tail: String = txt
            .chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(format!("ffmpeg 从播放缓存抽音轨失败：{tail}"));
    }
    Ok(())
}

/// 缓存直取：复用播放缓存、Range 补齐缺失块，再本地 ffmpeg 抽 wav。
///
/// `snapshot` 为启动时的缓存快照；缺失块数/字节在调用前由 App 判定是否允许立即执行。
pub async fn extract_audio_via_cache(
    drive: Arc<dyn Drive>,
    remote_path: &str,
    snapshot: wp_stream::CacheSnapshot,
    ffmpeg: &str,
    wav_out: &Path,
    stage: &Sender<Event>,
) -> Result<(), String> {
    let total = snapshot.total;
    let chunk = snapshot.chunk_bytes.max(1);
    let n = snapshot.ready.len();
    let mut missing: Vec<(usize, u64, u64)> = Vec::new();
    let mut missing_bytes = 0u64;
    for i in 0..n {
        if !snapshot.ready[i] {
            let start = i as u64 * chunk;
            if start >= total {
                continue;
            }
            let end = ((i as u64 + 1) * chunk).min(total) - 1;
            missing.push((i, start, end));
            missing_bytes += end - start + 1;
        }
    }
    let ready_count = n - missing.len();
    let _ = stage.send(Event::AiSubtitleStage(format!(
        "在线字幕：复用播放缓存 {ready_count}/{n} 块（{} MB），需补齐 {} 块（{} MB）…",
        total / (1024 * 1024),
        missing.len(),
        missing_bytes / (1024 * 1024),
    )));
    wp_core::log_info!(
        "AI 字幕",
        "在线缓存直取：总 {} 块，已缓存 {} 块，待补齐 {} 块 / {} MB（{}）",
        n,
        ready_count,
        missing.len(),
        missing_bytes / (1024 * 1024),
        snapshot.data_path.display()
    );

    if !snapshot.data_path.is_file() {
        return Err("播放缓存数据文件不存在".into());
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&snapshot.data_path)
        .map_err(|e| format!("打开播放缓存数据文件失败：{e}"))?;
    let cur_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if cur_len < total {
        file.set_len(total)
            .map_err(|e| format!("扩展缓存文件到 {total} 字节失败：{e}"))?;
    }

    if !missing.is_empty() {
        let link = drive
            .direct_link(remote_path)
            .await
            .map_err(|e| format!("补齐缓存：获取网盘直链失败：{e}"))?;
        if link.is_hls || link.url.trim().is_empty() {
            return Err("补齐缓存：不是普通 HTTP 直链".into());
        }
        let client = wp_net::build_client_default();
        let headers = link.headers.clone();
        let mut done_bytes = 0u64;
        let mut idx = 0usize;
        while idx < missing.len() {
            let end = (idx + FILL_CONCURRENCY).min(missing.len());
            let mut set = tokio::task::JoinSet::new();
            for &(i, start, finish) in &missing[idx..end] {
                let c = client.clone();
                let url = link.url.clone();
                let hs = headers.clone();
                set.spawn(async move {
                    (i, start, fetch_range_retry(&c, &url, &hs, start, finish).await)
                });
            }
            let mut got: Vec<(usize, u64, Result<Vec<u8>, String>)> = Vec::new();
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok(v) => got.push(v),
                    Err(e) => return Err(format!("补齐缓存分块任务失败：{e}")),
                }
            }
            for (i, start, res) in got {
                let data = res.map_err(|e| format!("补齐缓存第 {i} 块失败：{e}"))?;
                file.seek(SeekFrom::Start(start))
                    .map_err(|e| format!("定位缓存写入失败：{e}"))?;
                file.write_all(&data)
                    .map_err(|e| format!("写入缓存失败：{e}"))?;
                done_bytes += data.len() as u64;
            }
            file.flush()
                .map_err(|e| format!("刷新缓存写入失败：{e}"))?;
            idx = end;
            let pct = if missing_bytes > 0 {
                (done_bytes as f64 / missing_bytes as f64 * 100.0) as u32
            } else {
                100
            };
            let _ = stage.send(Event::AiSubtitleStage(format!(
                "在线字幕：正补齐播放缓存缺口 {pct}%（{}/{} MB，仅缺块走网络）…",
                done_bytes / (1024 * 1024),
                missing_bytes / (1024 * 1024)
            )));
        }
        wp_core::log_info!("AI 字幕", "播放缓存缺口已补齐：{} MB", done_bytes / (1024 * 1024));
    }
    drop(file);
    let _ = stage.send(Event::AiSubtitleStage(
        "播放缓存已完整：正在本地抽取音轨（不占播放带宽）…".into(),
    ));
    extract_local_audio(ffmpeg, &snapshot.data_path, wav_out).await?;
    Ok(())
}
