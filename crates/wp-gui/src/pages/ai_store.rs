//! 本地 AI 模型商店：在线拉取 Whisper GGML 模型目录、探测本机配置、推荐打分、
//! 下载安装（进度/网速）与卸载。
//!
//! - 在线来源：Hugging Face `ggerganov/whisper.cpp` 文件树 API（只读，不登录）。
//!   拉取成功会把文件大小缓存到数据目录 `AI模型商店.json`；下次离线可回退缓存/内置大小。
//! - 安装目录：`<数据目录>/工具/whisper/models/<ggml-*.bin>`（与本地 Whisper Provider 约定的目录一致）。
//! - 下载：后台线程 + reqwest 流式写 `.part` 临时文件，完成后原子重命名；失败清理 `.part`。
//! - 排序：已安装在前（按推荐分降序）；未安装在后（按推荐分降序）。
//! - 本模块只负责文件与状态，不直接改 AI 配置；安装/卸载完成事件由 AI 页处理并同步本地 Whisper Provider。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;

pub const HF_REPO: &str = "ggerganov/whisper.cpp";
const HF_TREE_API: &str =
    "https://huggingface.co/api/models/ggerganov/whisper.cpp/tree/main?recursive=false";
const HF_RESOLVE: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";
const STORE_CACHE_FILE: &str = "AI模型商店.json";

/// 下载根地址（默认 Hugging Face；可用环境变量指向镜像/本地测试服务器）。
fn download_base_url() -> String {
    std::env::var("WP_AI_STORE_BASE_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| HF_RESOLVE.to_string())
}

/// 上架模型（文件名固定为 whisper.cpp 的 multilingual ggml 文件名）。
struct ModelDef {
    file: &'static str,
    name: &'static str,
    intro: &'static str,
    reason: &'static str,
    /// 质量基础分（1–5）。
    quality: f32,
    /// 推荐档位：1 tiny / 2 base / 3 small / 4 medium / 5 turbo / 6 large。
    tier: u8,
    fallback_size: u64,
}

static DEFS: &[ModelDef] = &[
    ModelDef {
        file: "ggml-small.bin",
        name: "Whisper Small · 均衡推荐",
        intro: "多语言语音识别，中文电影/课程字幕的均衡首选。",
        reason: "6 核以上、16GB 内存可较流畅运行，准确率与速度均衡",
        quality: 4.8,
        tier: 3,
        fallback_size: 487_601_967,
    },
    ModelDef {
        file: "ggml-large-v3-turbo-q5_0.bin",
        name: "Whisper Large v3 Turbo · 高速高精度",
        intro: "大模型加速版（Q5 量化），长视频转写准确率更高。",
        reason: "8 核以上、16GB+ 内存体验更好；Q5 量化兼顾体积",
        quality: 4.7,
        tier: 5,
        fallback_size: 574_041_195,
    },
    ModelDef {
        file: "ggml-base.bin",
        name: "Whisper Base · 轻量均衡",
        intro: "体积小、速度快，日常短视频与普通对话字幕够用。",
        reason: "4 核、8GB 内存即可运行；低配电脑的稳妥选择",
        quality: 4.6,
        tier: 2,
        fallback_size: 147_951_465,
    },
    ModelDef {
        file: "ggml-medium-q5_0.bin",
        name: "Whisper Medium · 高精度",
        intro: "更高识别准确率（Q5 量化），适合清晰人声与长视频。",
        reason: "8 核、16GB 内存推荐；比 Small 更准但更慢",
        quality: 4.5,
        tier: 4,
        fallback_size: 539_212_467,
    },
    ModelDef {
        file: "ggml-large-v3-q5_0.bin",
        name: "Whisper Large v3 · 最高精度",
        intro: "Whisper 大模型 Q5 量化，复杂噪声/多语言场景最准。",
        reason: "16 核、32GB 内存更合适；CPU 转写耗时最长",
        quality: 4.4,
        tier: 6,
        fallback_size: 1_081_140_203,
    },
    ModelDef {
        file: "ggml-tiny.bin",
        name: "Whisper Tiny · 极速草稿",
        intro: "体积极小、转写最快，适合快速草稿与低配电脑。",
        reason: "2–4 核、8GB 内存也能跑；准确率一般，适合先出草稿",
        quality: 4.2,
        tier: 1,
        fallback_size: 77_691_713,
    },
];

#[derive(Clone, Default)]
pub struct Hardware {
    pub cores: usize,
    pub ram_gb: f64,
    pub ram_known: bool,
    pub os: String,
    pub arch: String,
}

impl Hardware {
    pub fn line(&self) -> String {
        let ram = if self.ram_known {
            format!("{:.0} GB 内存", self.ram_gb)
        } else {
            "内存未知".to_string()
        };
        format!(
            "本机：{} 逻辑核 · {} · {} {}",
            self.cores.max(1),
            ram,
            self.os,
            self.arch
        )
    }
}

/// 推荐档位（按 CPU 逻辑核 + 内存；保守假设 CPU 推理）。
pub fn recommend_tier(cores: usize, ram_gb: f64, ram_known: bool) -> u8 {
    if !ram_known {
        return if cores >= 8 {
            3
        } else if cores >= 4 {
            2
        } else {
            1
        };
    }
    if cores >= 12 && ram_gb >= 30.0 {
        5 // large-v3-turbo
    } else if cores >= 8 && ram_gb >= 14.0 {
        3 // small
    } else if cores >= 4 && ram_gb >= 7.0 {
        2 // base
    } else {
        1 // tiny
    }
}

pub fn recommended_name(cores: usize, ram_gb: f64, ram_known: bool) -> &'static str {
    let tier = recommend_tier(cores, ram_gb, ram_known);
    DEFS.iter()
        .find(|d| d.tier == tier)
        .map(|d| d.name)
        .unwrap_or("Whisper Base")
}

fn fit_text(tier: u8, rec: u8) -> &'static str {
    if tier == rec {
        "★ 最适合你的电脑配置"
    } else if tier < rec {
        "轻量档：更快，但准确率略低"
    } else if tier == rec + 1 {
        "可运行，CPU 转写会稍慢"
    } else {
        "高于本机推荐，可能较慢/内存吃紧"
    }
}

#[derive(Clone)]
pub struct DownloadView {
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: f64,
    pub percent: f32,
}

#[derive(Clone)]
pub struct StoreRow {
    pub file: String,
    pub name: String,
    pub intro: String,
    pub reason: String,
    pub rating: f32,
    pub size: u64,
    pub installed: bool,
    pub recommended: bool,
    pub download: Option<DownloadView>,
}

#[derive(Clone, Default)]
pub struct StoreSnapshot {
    pub loading: bool,
    pub error: Option<String>,
    pub hardware: Hardware,
    pub source: String,
    pub fetched_at: String,
    pub rows: Vec<StoreRow>,
    pub download_error: Option<String>,
    pub models_dir: String,
    pub recommended: String,
}

#[derive(Clone, Debug)]
pub enum StoreEvent {
    Installed { file: String, path: String },
    Uninstalled { file: String, path: String },
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct CachedCatalog {
    fetched_at: String,
    #[serde(default)]
    sizes: HashMap<String, u64>,
}

struct DownloadState {
    downloaded: u64,
    total: u64,
    speed: f64,
}

struct Runtime {
    loading: bool,
    loaded: bool,
    error: Option<String>,
    sizes: HashMap<String, u64>,
    hardware: Hardware,
    source: String,
    fetched_at: String,
    downloads: HashMap<String, DownloadState>,
    download_error: Option<String>,
    events: Vec<StoreEvent>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            loading: false,
            loaded: false,
            error: None,
            sizes: HashMap::new(),
            hardware: Hardware::default(),
            source: String::new(),
            fetched_at: String::new(),
            downloads: HashMap::new(),
            download_error: None,
            events: Vec::new(),
        }
    }
}

fn runtime() -> &'static Mutex<Runtime> {
    static RT: OnceLock<Mutex<Runtime>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(Runtime::default()))
}

pub fn models_dir(root: &Path) -> PathBuf {
    root.join("工具").join("whisper").join("models")
}

fn cache_path(root: &Path) -> PathBuf {
    root.join(STORE_CACHE_FILE)
}

pub fn ensure_loaded(root: &Path) {
    let mut rt = runtime().lock().unwrap();
    if rt.loading || rt.loaded {
        return;
    }
    rt.loading = true;
    rt.error = None;
    drop(rt);
    spawn_fetch(root.to_path_buf());
}

/// 强制重新从网络拉取模型目录（失败时回退缓存/内置大小）。
pub fn refresh(root: &Path) {
    let mut rt = runtime().lock().unwrap();
    if rt.loading {
        return;
    }
    rt.loading = true;
    rt.loaded = false;
    rt.error = None;
    rt.download_error = None;
    drop(rt);
    spawn_fetch(root.to_path_buf());
}

fn spawn_fetch(root: PathBuf) {
    std::thread::spawn(move || {
        let hardware = detect_hardware();
        let fetch = fetch_catalog(&root);
        let (sizes, fetched_at, source, error) = match fetch {
            Ok((sizes, fetched_at)) => (
                sizes,
                fetched_at,
                format!("Hugging Face · {HF_REPO}（在线拉取）"),
                None,
            ),
            Err(e) => {
                if let Ok(c) = read_cache(&root) {
                    if !c.sizes.is_empty() {
                        (
                            c.sizes,
                            c.fetched_at,
                            "本地缓存（上次在线拉取）".to_string(),
                            Some(format!("在线拉取失败：{e}（已回退本地缓存）")),
                        )
                    } else {
                        (
                            DEFS.iter().map(|d| (d.file.to_string(), d.fallback_size)).collect(),
                            String::new(),
                            "内置目录（在线拉取失败）".to_string(),
                            Some(format!("在线拉取失败：{e}")),
                        )
                    }
                } else {
                    (
                        DEFS.iter().map(|d| (d.file.to_string(), d.fallback_size)).collect(),
                        String::new(),
                        "内置目录（在线拉取失败）".to_string(),
                        Some(format!("在线拉取失败：{e}")),
                    )
                }
            }
        };
        let mut rt = runtime().lock().unwrap();
        rt.loading = false;
        rt.loaded = true;
        rt.sizes = sizes;
        rt.fetched_at = fetched_at;
        rt.source = source;
        rt.error = error;
        rt.hardware = hardware;
    });
}

fn read_cache(root: &Path) -> Result<CachedCatalog, String> {
    let text = std::fs::read_to_string(cache_path(root)).map_err(|e| e.to_string())?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
}

fn write_cache(root: &Path, sizes: &HashMap<String, u64>, fetched_at: &str) {
    let cache = CachedCatalog {
        fetched_at: fetched_at.to_string(),
        sizes: sizes.clone(),
    };
    if let Ok(text) = serde_json::to_string_pretty(&cache) {
        let _ = std::fs::create_dir_all(root);
        let _ = wp_core::paths::atomic_write(&cache_path(root), text.as_bytes());
    }
}

fn fetch_catalog(root: &Path) -> Result<(HashMap<String, u64>, String), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("初始化网络运行时失败：{e}"))?;
    let sizes = rt.block_on(fetch_hf_tree())?;
    let fetched_at = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    write_cache(root, &sizes, &fetched_at);
    Ok((sizes, fetched_at))
}

async fn fetch_hf_tree() -> Result<HashMap<String, u64>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("netdisk-manager-ai-store/1.0")
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))?;
    let resp = client
        .get(HF_TREE_API)
        .send()
        .await
        .map_err(|e| format!("请求 Hugging Face 失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Hugging Face 返回 HTTP {}", resp.status()));
    }
    let value: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("解析模型目录失败：{e}"))?;
    let mut sizes = HashMap::new();
    if let Some(arr) = value.as_array() {
        for item in arr {
            if item.get("type").and_then(|v| v.as_str()) != Some("file") {
                continue;
            }
            let Some(path) = item.get("path").and_then(|v| v.as_str()) else {
                continue;
            };
            if !DEFS.iter().any(|d| d.file == path) {
                continue;
            }
            let size = item
                .get("lfs")
                .and_then(|l| l.get("size"))
                .and_then(|v| v.as_u64())
                .or_else(|| item.get("size").and_then(|v| v.as_u64()))
                .unwrap_or(0);
            if size > 0 {
                sizes.insert(path.to_string(), size);
            }
        }
    }
    if sizes.is_empty() {
        return Err("在线目录中没有找到预期的 Whisper 模型".into());
    }
    Ok(sizes)
}

fn detect_hardware() -> Hardware {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let ram_bytes = total_ram_bytes();
    Hardware {
        cores,
        ram_gb: ram_bytes.map(|b| b as f64 / 1024.0 / 1024.0 / 1024.0).unwrap_or(0.0),
        ram_known: ram_bytes.is_some(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    }
}

fn total_ram_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory",
            ])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        text.trim().parse::<u64>().ok()
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb * 1024);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse::<u64>().ok()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub fn snapshot(root: &Path) -> StoreSnapshot {
    ensure_loaded(root);
    let rt = runtime().lock().unwrap();
    let hardware = rt.hardware.clone();
    let loading = rt.loading;
    let error = rt.error.clone();
    let source = rt.source.clone();
    let fetched_at = rt.fetched_at.clone();
    let download_error = rt.download_error.clone();
    let rec_tier = recommend_tier(hardware.cores, hardware.ram_gb, hardware.ram_known);
    let recommended = recommended_name(hardware.cores, hardware.ram_gb, hardware.ram_known).to_string();
    let dir = models_dir(root);
    let mut rows: Vec<StoreRow> = DEFS
        .iter()
        .map(|d| {
            let size = rt
                .sizes
                .get(d.file)
                .copied()
                .filter(|s| *s > 0)
                .unwrap_or(d.fallback_size);
            let installed = dir.join(d.file).is_file();
            let download = rt.downloads.get(d.file).map(|s| {
                let total = if s.total > 0 { s.total } else { size };
                DownloadView {
                    downloaded: s.downloaded,
                    total,
                    speed_bps: s.speed,
                    percent: if total > 0 {
                        (s.downloaded as f32 / total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    },
                }
            });
            let recommended = d.tier == rec_tier;
            let rating = (d.quality + if recommended { 0.2 } else { 0.0 }).min(5.0);
            let reason = format!(
                "推荐理由：{}（{}）",
                d.reason,
                fit_text(d.tier, rec_tier)
            );
            StoreRow {
                file: d.file.to_string(),
                name: d.name.to_string(),
                intro: d.intro.to_string(),
                reason,
                rating,
                size,
                installed,
                recommended,
                download,
            }
        })
        .collect();
    // 已安装在前；组内按推荐分从高到低（同分按档位、名称稳定排序）。
    rows.sort_by(|a, b| {
        b.installed
            .cmp(&a.installed)
            .then_with(|| b.rating.partial_cmp(&a.rating).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.file.cmp(&b.file))
    });
    StoreSnapshot {
        loading,
        error,
        hardware,
        source,
        fetched_at,
        rows,
        download_error,
        models_dir: dir.display().to_string(),
        recommended,
    }
}

/// 开始安装（后台下载）。已安装/正在下载时返回 Err。
pub fn start_install(root: &Path, file: &str) -> Result<(), String> {
    let Some(def) = DEFS.iter().find(|d| d.file == file) else {
        return Err(format!("未知模型：{file}"));
    };
    let dir = models_dir(root);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建模型目录失败：{e}"))?;
    let final_path = dir.join(file);
    if final_path.is_file() {
        return Err("该模型已安装".into());
    }
    {
        let mut rt = runtime().lock().unwrap();
        if rt.downloads.contains_key(file) {
            return Err("该模型正在下载".into());
        }
        rt.download_error = None;
        rt.downloads.insert(
            file.to_string(),
            DownloadState {
                downloaded: 0,
                total: def.fallback_size,
                speed: 0.0,
            },
        );
    }
    let file_owned = file.to_string();
    let url = format!("{}/{}", download_base_url(), file);
    let fallback_size = def.fallback_size;
    let root_owned = root.to_path_buf();
    std::thread::spawn(move || {
        let part = dir.join(format!("{file_owned}.part"));
        let result = download_one(&url, &part, &file_owned, fallback_size);
        let mut rt = runtime().lock().unwrap();
        rt.downloads.remove(&file_owned);
        match result {
            Ok(()) => match std::fs::rename(&part, &final_path) {
                Ok(()) => {
                    let path = final_path.to_string_lossy().to_string();
                    let _ = root_owned;
                    rt.events.push(StoreEvent::Installed {
                        file: file_owned,
                        path,
                    });
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&part);
                    rt.download_error = Some(format!("安装 {file_owned} 失败：重命名文件失败（{e}）"));
                }
            },
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                rt.download_error = Some(format!("下载 {file_owned} 失败：{e}"));
            }
        }
    });
    Ok(())
}

fn download_one(url: &str, part: &Path, file: &str, fallback_size: u64) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("初始化下载运行时失败：{e}"))?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(3600))
            .user_agent("netdisk-manager-ai-store/1.0")
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))?;
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("请求下载地址失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载服务器返回 HTTP {}", resp.status()));
        }
        let total = resp.content_length().unwrap_or(fallback_size);
        {
            let mut state = runtime().lock().unwrap();
            if let Some(d) = state.downloads.get_mut(file) {
                if total > 0 {
                    d.total = total;
                }
            }
        }
        let mut file_handle = tokio::fs::File::create(part)
            .await
            .map_err(|e| format!("创建临时文件失败：{e}"))?;
        use tokio::io::AsyncWriteExt;
        let mut stream = resp.bytes_stream();
        let mut downloaded: u64 = 0;
        let mut last_tick = Instant::now();
        let mut last_bytes: u64 = 0;
        let mut speed: f64 = 0.0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("下载中断：{e}"))?;
            file_handle
                .write_all(&chunk)
                .await
                .map_err(|e| format!("写入模型文件失败：{e}"))?;
            downloaded += chunk.len() as u64;
            if last_tick.elapsed() >= Duration::from_millis(250) {
                let elapsed = last_tick.elapsed().as_secs_f64().max(0.001);
                let instant = (downloaded.saturating_sub(last_bytes)) as f64 / elapsed;
                speed = if speed <= 0.0 {
                    instant
                } else {
                    speed * 0.65 + instant * 0.35
                };
                last_tick = Instant::now();
                last_bytes = downloaded;
                let mut state = runtime().lock().unwrap();
                if let Some(d) = state.downloads.get_mut(file) {
                    d.downloaded = downloaded;
                    d.speed = speed;
                    if d.total == 0 {
                        d.total = total;
                    }
                }
            }
        }
        file_handle
            .flush()
            .await
            .map_err(|e| format!("刷新模型文件失败：{e}"))?;
        drop(file_handle);
        {
            let mut state = runtime().lock().unwrap();
            if let Some(d) = state.downloads.get_mut(file) {
                d.downloaded = downloaded;
                d.speed = speed;
                if d.total == 0 {
                    d.total = total;
                }
            }
        }
        if downloaded == 0 {
            return Err("下载内容为空".into());
        }
        Ok(())
    })
}

/// 卸载模型（删除文件）。
pub fn uninstall(root: &Path, file: &str) -> Result<(), String> {
    if runtime().lock().unwrap().downloads.contains_key(file) {
        return Err("模型正在下载中，请等待完成".into());
    }
    let path = models_dir(root).join(file);
    if !path.is_file() {
        return Err("模型未安装".into());
    }
    std::fs::remove_file(&path).map_err(|e| format!("删除模型文件失败：{e}"))?;
    let mut rt = runtime().lock().unwrap();
    rt.download_error = None;
    rt.events.push(StoreEvent::Uninstalled {
        file: file.to_string(),
        path: path.to_string_lossy().to_string(),
    });
    Ok(())
}

/// 取出已经完成的安装/卸载事件（每次取后清空）。
pub fn take_events() -> Vec<StoreEvent> {
    let mut rt = runtime().lock().unwrap();
    std::mem::take(&mut rt.events)
}

/// 是否有下载在进行（用于 UI 请求重绘）。
pub fn has_active_downloads() -> bool {
    !runtime().lock().unwrap().downloads.is_empty()
}

/// 测试/调试：清空运行时（不删文件）。
#[cfg(test)]
fn reset_runtime() {
    *runtime().lock().unwrap() = Runtime::default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// ai_store 的测试共享全局 Runtime / 环境变量，必须串行。
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn recommend_tier_scales_with_hardware() {
        let _g = TEST_LOCK.lock().unwrap();
        assert_eq!(recommend_tier(2, 4.0, true), 1);
        assert_eq!(recommend_tier(4, 8.0, true), 2);
        assert_eq!(recommend_tier(8, 16.0, true), 3);
        assert_eq!(recommend_tier(16, 32.0, true), 5);
        assert_eq!(recommend_tier(8, 0.0, false), 3);
    }

    #[test]
    fn catalog_defs_are_unique_and_whisper_ggml() {
        let _g = TEST_LOCK.lock().unwrap();
        let mut names: Vec<&str> = DEFS.iter().map(|d| d.file).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), DEFS.len());
        assert!(DEFS.iter().all(|d| d.file.starts_with("ggml-") && d.file.ends_with(".bin")));
        assert!(DEFS.iter().all(|d| (1..=6).contains(&d.tier)));
        assert!(DEFS.iter().all(|d| d.quality >= 1.0 && d.quality <= 5.0));
    }

    #[test]
    fn snapshot_sorts_installed_first_then_rating() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("wp-ai-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 固定硬件 8 核 / 16GB：Small 是推荐档（4.8+0.2=5.0）。
        {
            let mut rt = runtime().lock().unwrap();
            *rt = Runtime::default();
            rt.loaded = true;
            rt.hardware = Hardware {
                cores: 8,
                ram_gb: 16.0,
                ram_known: true,
                os: "windows".into(),
                arch: "x86_64".into(),
            };
            rt.sizes = DEFS.iter().map(|d| (d.file.to_string(), d.fallback_size)).collect();
        }
        // 安装 base 和 large-v3（rating 较低的已安装模型），应排在未安装的 Small 之前。
        let md = models_dir(&dir);
        std::fs::create_dir_all(&md).unwrap();
        std::fs::write(md.join("ggml-base.bin"), b"x").unwrap();
        std::fs::write(md.join("ggml-large-v3-q5_0.bin"), b"x").unwrap();
        let snap = snapshot(&dir);
        assert_eq!(snap.rows.len(), DEFS.len());
        assert!(snap.rows[0].installed && snap.rows[1].installed);
        assert_eq!(snap.rows[0].file, "ggml-base.bin"); // 已安装内 rating 4.6 > 4.4
        assert_eq!(snap.rows[1].file, "ggml-large-v3-q5_0.bin");
        assert!(!snap.rows[2].installed);
        assert_eq!(snap.rows[2].file, "ggml-small.bin"); // 未安装内推荐分最高
        assert!(snap.rows[2].recommended);
        // 卸载事件
        uninstall(&dir, "ggml-base.bin").unwrap();
        let ev = take_events();
        assert!(matches!(ev.as_slice(), [StoreEvent::Uninstalled { file, .. }] if file == "ggml-base.bin"));
        let snap2 = snapshot(&dir);
        assert_eq!(snap2.rows[0].file, "ggml-large-v3-q5_0.bin"); // 仅剩 large 已安装
        assert_eq!(snap2.rows[1].file, "ggml-small.bin");
        reset_runtime();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_downloads_from_local_mirror_and_uninstall() {
        let _g = TEST_LOCK.lock().unwrap();
        // 本地 HTTP mock：模拟镜像源返回一小段 ggml 内容（避免测试依赖外网/大文件）。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let body_for_server = body.clone();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_for_server.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body_for_server);
                let _ = stream.flush();
            }
        });
        let dir = std::env::temp_dir().join(format!(
            "wp-ai-store-install-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        reset_runtime();
        std::env::set_var("WP_AI_STORE_BASE_URL", format!("http://{addr}"));

        start_install(&dir, "ggml-tiny.bin").unwrap();
        let mut installed = false;
        for _ in 0..200 {
            for ev in take_events() {
                if let StoreEvent::Installed { file, path } = ev {
                    assert_eq!(file, "ggml-tiny.bin");
                    assert_eq!(std::fs::read(&path).unwrap(), body);
                    installed = true;
                }
            }
            if installed {
                break;
            }
            let derr = runtime().lock().unwrap().download_error.clone();
            assert!(derr.is_none(), "下载不应失败：{derr:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = server.join();
        std::env::remove_var("WP_AI_STORE_BASE_URL");
        assert!(installed, "应收到安装完成事件");
        assert!(models_dir(&dir).join("ggml-tiny.bin").is_file());
        assert!(!models_dir(&dir).join("ggml-tiny.bin.part").exists());

        uninstall(&dir, "ggml-tiny.bin").unwrap();
        let ev = take_events();
        assert!(matches!(
            ev.as_slice(),
            [StoreEvent::Uninstalled { file, .. }] if file == "ggml-tiny.bin"
        ));
        assert!(!models_dir(&dir).join("ggml-tiny.bin").exists());

        reset_runtime();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
