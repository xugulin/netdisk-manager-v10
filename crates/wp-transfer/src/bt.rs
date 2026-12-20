//! 无界面 BT 任务管理器（合法自有/开放内容）。
//!
//! 两条引擎：
//! * `libtorrent`：qBittorrent 同款内核的 Python 薄封装 sidecar（`tools/bt/libtorrent_core.py` 内嵌到
//!   `<数据目录>/工具/bt/` 后运行）；DHT/LSD/PEX、tracker、peers、限速、WebSeed、做种参数齐全。
//! * `aria2`：复用已有 aria2c，走 `--bt-tracker`/`--bt-max-peers`/`--seed-time` 等 BitTorrent 能力（备用/轻量）。
//!
//! 与 `TransferEngine` 解耦：BT 任务单独列表（`bt_tasks.json`），在传输页展示与播放；
//! 完成后按 `content_first` 计算 SHA-256/MD5/快速指纹、写 `.wpmeta.json`、记入内容索引。
//! Tracker 由 `legal::ensure_trackers` 从 XIU2/TrackersListCollection 获取并缓存。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};

use wp_core::config::DownloadConfig;
use wp_core::{Error, Result};

use crate::aria2::{self, Aria2BtOptions, Aria2BtProgress};
use crate::legal;

/// 内嵌 libtorrent 薄封装；构建时从仓库 `tools/bt/libtorrent_core.py` 读取，运行期写到数据目录。
const LIBTORRENT_CORE_PY: &str = include_str!("../../../tools/bt/libtorrent_core.py");

const BT_TASKS_FILE: &str = "bt_tasks.json";
const CONTENT_INDEX_FILE: &str = "内容索引.jsonl";

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum BtState {
    #[default]
    Queued,
    Running,
    Done,
    Failed,
    Canceled,
}

impl BtState {
    pub fn label(&self) -> &'static str {
        match self {
            BtState::Queued => "排队中",
            BtState::Running => "进行中",
            BtState::Done => "已完成",
            BtState::Failed => "失败",
            BtState::Canceled => "已取消",
        }
    }
    pub fn is_finished(&self) -> bool {
        matches!(self, BtState::Done | BtState::Failed | BtState::Canceled)
    }
    pub fn is_active(&self) -> bool {
        matches!(self, BtState::Queued | BtState::Running)
    }
}

/// 一条 BT 任务（可持久化到 `bt_tasks.json`）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BtTask {
    pub id: String,
    /// magnet URI 或本地 `.torrent` 路径（用户输入；不公开分享）
    pub source: String,
    /// 展示名（magnet dn / torrent 文件名 / 主文件名）
    pub name: String,
    pub save_dir: String,
    /// 主文件（最大媒体文件/最大文件）；用于播放/打开
    pub local_path: String,
    /// 本次任务产出的所有普通文件（绝对路径）
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub done: u64,
    #[serde(default)]
    pub speed: f64,
    #[serde(default)]
    pub peers: u32,
    #[serde(default)]
    pub seeds: u32,
    #[serde(default)]
    pub state: BtState,
    #[serde(default)]
    pub error: String,
    /// `libtorrent` / `aria2`
    #[serde(default)]
    pub engine: String,
    #[serde(default)]
    pub note: String,
    /// 主文件 SHA-256（内容一致优先）
    #[serde(default)]
    pub content_sha256: String,
    #[serde(default)]
    pub verified: bool,
    /// 可选期望 SHA-256（主文件）；非空时严格比对，不一致判失败
    #[serde(default)]
    pub expected_sha256: String,
    #[serde(default)]
    pub created: i64,
    #[serde(default)]
    pub updated: i64,
}

impl BtTask {
    pub fn progress(&self) -> f32 {
        if self.total > 0 {
            (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }
    /// 已完成且主文件存在时，可交给播放器。
    pub fn playable_path(&self) -> Option<PathBuf> {
        if self.state != BtState::Done || self.local_path.is_empty() {
            return None;
        }
        let p = PathBuf::from(&self.local_path);
        let ok = std::fs::metadata(&p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false);
        (ok && is_media_path(&p)).then_some(p)
    }
    pub fn open_target(&self) -> Option<PathBuf> {
        if !self.local_path.is_empty() {
            let p = PathBuf::from(&self.local_path);
            if p.is_file() {
                return p.parent().map(|x| x.to_path_buf()).or(Some(p));
            }
            if p.is_dir() {
                return Some(p);
            }
        }
        (!self.save_dir.is_empty() && Path::new(&self.save_dir).exists())
            .then(|| PathBuf::from(&self.save_dir))
    }
}

fn is_media_path(p: &Path) -> bool {
    let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "mp4" | "m4v" | "mkv" | "webm" | "avi" | "mov" | "wmv" | "flv" | "ts" | "m2ts" | "mts"
            | "mpg" | "mpeg" | "mp3" | "flac" | "aac" | "m4a" | "wav" | "ogg" | "opus"
    )
}

struct BtOptions {
    download: DownloadConfig,
    data_dir: PathBuf,
    download_dir: PathBuf,
}

struct BtEntry {
    task: BtTask,
    cancel: Arc<AtomicBool>,
}

struct BtInner {
    entries: Mutex<Vec<BtEntry>>,
    opts: Mutex<BtOptions>,
    rt: Mutex<Option<tokio::runtime::Handle>>,
    seq: AtomicU64,
}

impl BtInner {
    fn tasks_file(&self) -> PathBuf {
        self.opts.lock().unwrap().data_dir.join(BT_TASKS_FILE)
    }
    fn content_index(&self) -> PathBuf {
        self.opts.lock().unwrap().data_dir.join(CONTENT_INDEX_FILE)
    }
    fn update(&self, id: &str, f: impl FnOnce(&mut BtTask)) {
        let mut es = self.entries.lock().unwrap();
        if let Some(e) = es.iter_mut().find(|e| e.task.id == id) {
            f(&mut e.task);
            e.task.updated = now_ts();
        }
    }
    fn save(&self) {
        let es = self.entries.lock().unwrap();
        let tasks: Vec<BtTask> = es.iter().map(|e| e.task.clone()).collect();
        drop(es);
        let path = self.tasks_file();
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        match serde_json::to_vec_pretty(&tasks) {
            Ok(bytes) => {
                if let Err(e) = wp_core::paths::atomic_write(&path, &bytes) {
                    wp_core::log_warn!("BT", "保存 BT 任务失败：{e}");
                }
            }
            Err(e) => wp_core::log_warn!("BT", "序列化 BT 任务失败：{e}"),
        }
    }
}

/// 无界面 BT 任务管理器（GUI 持有；内部 Arc 可克隆进任务）。
#[derive(Clone)]
pub struct BtManager {
    inner: Arc<BtInner>,
}

impl BtManager {
    pub fn new(download: DownloadConfig, data_dir: PathBuf, download_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(BtInner {
                entries: Mutex::new(Vec::new()),
                opts: Mutex::new(BtOptions { download, data_dir, download_dir }),
                rt: Mutex::new(None),
                seq: AtomicU64::new(1),
            }),
        }
    }

    pub fn set_runtime(&self, rt: tokio::runtime::Handle) {
        *self.inner.rt.lock().unwrap() = Some(rt);
    }

    pub fn update_config(&self, download: &DownloadConfig) {
        self.inner.opts.lock().unwrap().download = download.clone();
    }

    pub fn set_download_dir(&self, dir: PathBuf) {
        self.inner.opts.lock().unwrap().download_dir = dir;
    }

    pub fn tasks(&self) -> Vec<BtTask> {
        let mut v: Vec<BtTask> = self.inner.entries.lock().unwrap().iter().map(|e| e.task.clone()).collect();
        v.sort_by(|a, b| b.created.cmp(&a.created).then(b.id.cmp(&a.id)));
        v
    }

    fn tasks_file(&self) -> PathBuf {
        self.inner.tasks_file()
    }

    /// 启动时读取历史；未完成的任务标为已取消（避免重启后自动跑未知 BT 任务）。
    pub fn load(&self) -> usize {
        let path = self.tasks_file();
        let Ok(text) = std::fs::read_to_string(&path) else { return 0; };
        let Ok(mut tasks) = serde_json::from_str::<Vec<BtTask>>(&text) else { return 0; };
        for t in tasks.iter_mut() {
            if t.state.is_active() {
                t.state = BtState::Canceled;
                t.error = "上次任务未完成（应用重启中断）；如需继续请重新添加".into();
                t.speed = 0.0;
            }
        }
        let n = tasks.len();
        let mut es = self.inner.entries.lock().unwrap();
        es.clear();
        for t in tasks {
            es.push(BtEntry { task: t, cancel: Arc::new(AtomicBool::new(false)) });
        }
        n
    }

    pub fn save(&self) {
        self.inner.save();
    }

    /// 加入 BT 任务；source 可为 magnet:... 或本地 .torrent 路径；返回任务 id。
    pub fn enqueue(&self, source: &str, save_dir: Option<PathBuf>, expected_sha256: Option<String>) -> Result<String> {
        let source = source.trim().to_string();
        if source.is_empty() {
            return Err(Error::other("BT 源为空：请填写 magnet: 链接或 .torrent 文件路径"));
        }
        let (dl, data_dir, download_dir) = {
            let o = self.inner.opts.lock().unwrap();
            (o.download.clone(), o.data_dir.clone(), o.download_dir.clone())
        };
        if !dl.bt_libtorrent && !dl.bt_aria2 {
            return Err(Error::other("BT 下载已关闭：请在 设置 → 合法替代与内容一致 中开启 libtorrent 核心或 aria2 BT"));
        }
        if source.starts_with("magnet:") {
            // 无界面核心里没有全局“搜索”功能；只接受用户提供的 magnet/torrent。
        } else if !Path::new(&source).is_file() {
            return Err(Error::other(format!("找不到 .torrent 文件：{source}（请填写绝对路径，或使用 magnet: 链接）")));
        }
        let id = format!("bt-{}-{}", now_ts(), self.inner.seq.fetch_add(1, Ordering::Relaxed));
        let name = initial_name(&source);
        let dir = save_dir.unwrap_or_else(|| download_dir.join("BT").join(&id));
        let _ = std::fs::create_dir_all(&dir);
        let now = now_ts();
        let task = BtTask {
            id: id.clone(),
            source: source.clone(),
            name,
            save_dir: dir.to_string_lossy().to_string(),
            local_path: String::new(),
            files: Vec::new(),
            total: 0,
            done: 0,
            speed: 0.0,
            peers: 0,
            seeds: 0,
            state: BtState::Queued,
            error: String::new(),
            engine: String::new(),
            note: String::new(),
            content_sha256: String::new(),
            verified: false,
            expected_sha256: expected_sha256.unwrap_or_default().trim().to_ascii_lowercase(),
            created: now,
            updated: now,
        };
        wp_core::log_info!("BT", "新增 BT 任务 {}：{}（保存到 {}）", id, task.name, task.save_dir);
        let _ = data_dir;
        self.inner.entries.lock().unwrap().push(BtEntry { task, cancel: Arc::new(AtomicBool::new(false)) });
        self.inner.save();
        self.schedule(&id);
        Ok(id)
    }

    fn schedule(&self, id: &str) {
        let rt = self.inner.rt.lock().unwrap().clone();
        let Some(rt) = rt else {
            wp_core::log_warn!("BT", "未设置 tokio runtime，BT 任务 {} 保持排队", id);
            return;
        };
        let mgr = self.clone();
        let id2 = id.to_string();
        rt.spawn(async move { mgr.run_task(id2).await });
    }

    /// 取消任务（排队中直接取消；运行中由子进程循环看到取消标记后杀进程）。
    pub fn cancel(&self, id: &str) {
        let mut es = self.inner.entries.lock().unwrap();
        if let Some(e) = es.iter_mut().find(|e| e.task.id == id) {
            e.cancel.store(true, Ordering::Relaxed);
            if e.task.state == BtState::Queued {
                e.task.state = BtState::Canceled;
                e.task.error = "已取消".into();
            }
            e.task.updated = now_ts();
        }
        drop(es);
        self.inner.save();
    }

    /// 移除任务记录（运行中的先请求取消；不删除已下载文件）。
    pub fn remove(&self, id: &str) {
        let mut es = self.inner.entries.lock().unwrap();
        if let Some(pos) = es.iter().position(|e| e.task.id == id) {
            es[pos].cancel.store(true, Ordering::Relaxed);
            es.remove(pos);
        }
        drop(es);
        self.inner.save();
    }

    pub fn clear_finished(&self) {
        self.inner.entries.lock().unwrap().retain(|e| !e.task.state.is_finished());
        self.inner.save();
    }

    /// 更新/读取 XIU2 trackers；返回用于 BT 的 tracker 列表（失败返回已有缓存或空，不阻塞任务启动）。
    async fn load_trackers_for_task(&self, dl: &DownloadConfig) -> (Vec<String>, String) {
        if !dl.bt_trackers {
            return (Vec::new(), "trackers 关闭".into());
        }
        let data_dir = self.inner.opts.lock().unwrap().data_dir.clone();
        let tracker_dir = data_dir.join("工具").join("trackers");
        let age = (dl.bt_trackers_update_hours.max(1) as u64) * 3600;
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(25))
            .user_agent("wp-bt/1.0 (XIU2 TrackersListCollection)")
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                wp_core::log_warn!("BT", "创建 tracker 客户端失败：{e}");
                return (legal::load_trackers(&tracker_dir, &dl.bt_trackers_mode), format!("tracker 客户端失败：{e}"));
            }
        };
        match legal::ensure_trackers(&client, &tracker_dir, age).await {
            Ok(set) => {
                let list = if dl.bt_trackers_mode == "best" { set.best } else { set.all };
                let count = list.len();
                wp_core::log_info!("BT", "XIU2 trackers 就绪：{} 个（模式 {}）", count, dl.bt_trackers_mode);
                (list, format!("XIU2 trackers：{} 个", count))
            }
            Err(e) => {
                wp_core::log_warn!("BT", "获取 XIU2 trackers 失败（继续用内置/DHT）：{e}");
                let list = legal::load_trackers(&tracker_dir, &dl.bt_trackers_mode);
                (list, format!("trackers 获取失败：{e}"))
            }
        }
        .pipe(|(list, msg)| {
            // 把实际使用的 tracker 列表写入 active.txt，供 libtorrent sidecar 读取。
            if !list.is_empty() {
                let dir = data_dir.join("工具").join("trackers");
                let _ = std::fs::create_dir_all(&dir);
                let active = dir.join("active.txt");
                let _ = std::fs::write(&active, list.join("\n"));
            }
            (list, msg)
        })
    }

    async fn run_task(&self, id: String) {
        let (source, save_dir, cancel, expected, dl, data_dir) = {
            let es = self.inner.entries.lock().unwrap();
            let Some(e) = es.iter().find(|e| e.task.id == id) else { return; };
            let o = self.inner.opts.lock().unwrap();
            (e.task.source.clone(), PathBuf::from(&e.task.save_dir), e.cancel.clone(), e.task.expected_sha256.clone(), o.download.clone(), o.data_dir.clone())
        };
        if cancel.load(Ordering::Relaxed) {
            self.mark_canceled(&id);
            return;
        }
        self.inner.update(&id, |t| {
            t.state = BtState::Running;
            t.error.clear();
            t.speed = 0.0;
        });
        self.inner.save();

        let tracker_dir = data_dir.join("工具").join("trackers");
        let tracker_file = tracker_dir.join("active.txt");

        // 选择引擎：libtorrent 优先（若可用）；不可用则退回 aria2 BT。
        let mut engine = "";
        let mut lt_prepare_err: Option<String> = None;
        let mut py: Option<PyCmd> = None;
        let mut script: Option<PathBuf> = None;
        if dl.bt_libtorrent {
            match prepare_libtorrent(&data_dir, &dl).await {
                Ok((p, s)) => {
                    engine = "libtorrent";
                    py = Some(p);
                    script = Some(s);
                }
                Err(e) => {
                    lt_prepare_err = Some(e.clone());
                    wp_core::log_warn!("BT", "libtorrent 核心不可用：{e}");
                }
            }
        }
        if engine.is_empty() {
            if dl.bt_aria2 {
                engine = "aria2";
            } else {
                self.mark_failed(&id, &format!("libtorrent 核心不可用且 aria2 BT 已关闭：{}", lt_prepare_err.unwrap_or_default()));
                return;
            }
        }
        self.inner.update(&id, |t| t.engine = engine.to_string());

        let (trackers, tracker_msg) = self.load_trackers_for_task(&dl).await;
        let web_seeds = build_web_seeds(&dl);

        let result: Result<Vec<PathBuf>> = if engine == "libtorrent" {
            run_libtorrent(&self.inner, &id, &source, &save_dir, &cancel, &dl, py.as_ref().unwrap(), script.as_ref().unwrap(), &tracker_file, &web_seeds).await
        } else {
            run_aria2_engine(&self.inner, &id, &source, &save_dir, &cancel, &dl, &data_dir, &trackers).await
        };

        match result {
            Ok(mut files) => {
                if files.is_empty() {
                    self.mark_failed(&id, "BT 完成但未发现输出文件");
                    return;
                }
                files.sort();
                let primary = pick_primary(&files);
                self.inner.update(&id, |t| {
                    t.local_path = primary.to_string_lossy().to_string();
                    t.files = files.iter().map(|p| p.to_string_lossy().to_string()).collect();
                    if t.name.trim().is_empty() || t.name.starts_with(" BT任务") {
                        t.name = primary.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| t.name.clone());
                    }
                    t.note = tracker_msg.clone();
                });
                if dl.content_first {
                    if let Err(e) = self.verify_files(&id, &files, &primary, &expected, &data_dir).await {
                        self.mark_failed(&id, &e);
                        return;
                    }
                } else if !expected.trim().is_empty() {
                    // 即使关闭 content_first，用户显式填写的期望哈希仍必须校验。
                    match verify_expected(&primary, &expected).await {
                        Ok(fp) => {
                            self.inner.update(&id, |t| { t.content_sha256 = fp.sha256; t.verified = true; });
                        }
                        Err(e) => { self.mark_failed(&id, &e); return; }
                    }
                }
                self.inner.update(&id, |t| {
                    t.state = BtState::Done;
                    t.done = t.total.max(t.done);
                    t.speed = 0.0;
                    t.updated = now_ts();
                    if t.note.is_empty() { t.note = "BT 下载完成".into(); }
                });
                wp_core::log_info!("BT", "BT 任务 {} 完成：{}", id, primary.display());
                self.inner.save();
            }
            Err(e) => {
                if e.is_canceled() || cancel.load(Ordering::Relaxed) {
                    self.mark_canceled(&id);
                } else {
                    self.mark_failed(&id, &e.to_string());
                }
            }
        }
    }

    fn mark_failed(&self, id: &str, msg: &str) {
        wp_core::log_warn!("BT", "BT 任务 {} 失败：{}", id, msg);
        self.inner.update(id, |t| {
            t.state = BtState::Failed;
            t.error = msg.to_string();
            t.speed = 0.0;
            t.updated = now_ts();
        });
        self.inner.save();
    }

    fn mark_canceled(&self, id: &str) {
        self.inner.update(id, |t| {
            t.state = BtState::Canceled;
            t.error = "已取消（已下载部分保留）".into();
            t.speed = 0.0;
            t.updated = now_ts();
        });
        self.inner.save();
    }

    async fn verify_files(&self, id: &str, files: &[PathBuf], primary: &Path, expected: &str, _data_dir: &Path) -> std::result::Result<(), String> {
        let index = self.inner.content_index();
        let mut primary_sha = String::new();
        let mut verified_count = 0usize;
        for p in files {
            let p2 = p.clone();
            let fp = tokio::task::spawn_blocking(move || legal::fingerprint_file(&p2))
                .await
                .map_err(|e| format!("内容校验任务失败：{e}"))?
                .map_err(|e| format!("内容指纹计算失败（{}）：{e}", p.display()))?;
            if !expected.trim().is_empty() && p == primary {
                if !fp.sha256.eq_ignore_ascii_case(expected.trim()) {
                    return Err(format!(
                        "内容校验失败：期望 SHA-256 {}，实际 {}（{}）",
                        expected.trim(),
                        fp.sha256,
                        p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default()
                    ));
                }
            }
            if p == primary { primary_sha = fp.sha256.clone(); }
            let p3 = p.clone();
            let fp2 = fp.clone();
            let index2 = index.clone();
            let source = format!("bt:{}", id);
            tokio::task::spawn_blocking(move || -> wp_core::Result<()> {
                legal::write_sidecar(&p3, &fp2, &source)?;
                legal::append_content_index(&index2, &fp2, &p3, &source)?;
                Ok(())
            })
            .await
            .map_err(|e| format!("内容校验落盘失败：{e}"))?
            .map_err(|e| format!("内容校验落盘失败：{e}"))?;
            verified_count += 1;
        }
        self.inner.update(id, |t| {
            t.content_sha256 = primary_sha.clone();
            t.verified = true;
            let base = if expected.trim().is_empty() {
                format!("内容一致优先：已记录 {} 个文件的 SHA-256/MD5/快速指纹（主文件 {}…）", verified_count, &primary_sha[..primary_sha.len().min(12)])
            } else {
                format!("内容校验通过：SHA-256 与期望一致（{}…）；共 {} 个文件", &primary_sha[..primary_sha.len().min(12)], verified_count)
            };
            t.note = if t.note.trim().is_empty() { base } else { format!("{}；{}", t.note, base) };
        });
        Ok(())
    }
}

// `Option::pipe` 的小工具：Rust 标准库没有；这里用 trait 补上（避免额外依赖）。
trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R { f(self) }
}
impl<T> Pipe for T {}

async fn verify_expected(path: &Path, expected: &str) -> std::result::Result<legal::ContentFingerprint, String> {
    let p = path.to_path_buf(); let exp = expected.trim().to_string();
    tokio::task::spawn_blocking(move || legal::verify_sha256(&p, &exp))
        .await
        .map_err(|e| format!("内容校验任务失败：{e}"))?
        .map_err(|e| e.to_string())
}

fn pick_primary(files: &[PathBuf]) -> PathBuf {
    let mut media: Vec<&PathBuf> = files.iter().filter(|p| is_media_path(p)).collect();
    let pool: Vec<&PathBuf> = if media.is_empty() { files.iter().collect() } else { media.drain(..).collect() };
    pool.into_iter().max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)).cloned().unwrap_or_else(|| files[0].clone())
}

fn initial_name(source: &str) -> String {
    if let Some(rest) = source.strip_prefix("magnet:") {
        for part in rest.split('&') {
            if let Some(dn) = part.strip_prefix("dn=") {
                let s = dn.replace('+', " ");
                let decoded = percent_decode(&s);
                if !decoded.trim().is_empty() { return decoded; }
            }
        }
        return "magnet 任务".into();
    }
    Path::new(source).file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| "BT 任务".into())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes(); let mut out = Vec::with_capacity(b.len()); let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) { out.push(v); i += 3; continue; }
        }
        out.push(b[i]); i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 把 `mirror_urls`（合法自备镜像/WebSeed）展开；`ipfs://CID` 在开启内容寻址时经网关转换。
pub fn build_web_seeds(dl: &DownloadConfig) -> Vec<String> {
    let mut out = Vec::new();
    let gw = dl.ipfs_gateway.trim().trim_end_matches('/');
    for raw in &dl.mirror_urls {
        let s = raw.trim();
        if s.is_empty() { continue; }
        if let Some(cid) = s.strip_prefix("ipfs://") {
            if dl.legal_ipfs_webseed && !cid.trim().is_empty() && !gw.is_empty() {
                out.push(format!("{}/{}", gw, cid.trim().trim_start_matches("ipfs/")));
            }
        } else if s.starts_with("http://") || s.starts_with("https://") {
            if dl.legal_mirrors || dl.legal_ipfs_webseed { out.push(s.to_string()); }
        }
    }
    out.sort(); out.dedup(); out
}

// ───────────────────────── libtorrent sidecar ─────────────────────────

#[derive(Clone)]
struct PyCmd { exe: String, prefix: Vec<String> }

async fn run_py(py: &PyCmd, args: &[&str]) -> std::result::Result<std::process::Output, String> {
    let mut cmd = tokio::process::Command::new(&py.exe);
    cmd.args(&py.prefix).args(args);
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output().await.map_err(|e| format!("启动 Python 失败（{}）：{e}", py.exe))
}

async fn prepare_libtorrent(data_dir: &Path, dl: &DownloadConfig) -> std::result::Result<(PyCmd, PathBuf), String> {
    let tool_dir = data_dir.join("工具").join("bt");
    std::fs::create_dir_all(&tool_dir).map_err(|e| format!("创建 BT 工具目录失败：{e}"))?;
    let script = tool_dir.join("libtorrent_core.py");
    std::fs::write(&script, LIBTORRENT_CORE_PY).map_err(|e| format!("写入 libtorrent sidecar 失败：{e}"))?;

    let mut cands: Vec<PyCmd> = Vec::new();
    let cfg = dl.bt_python.trim();
    if !cfg.is_empty() {
        cands.push(PyCmd { exe: cfg.to_string(), prefix: Vec::new() });
    } else if let Ok(env) = std::env::var("WP_PYTHON") {
        if !env.trim().is_empty() { cands.push(PyCmd { exe: env.trim().to_string(), prefix: Vec::new() }); }
    }
    if cfg.is_empty() {
        cands.push(PyCmd { exe: "python".into(), prefix: Vec::new() });
        cands.push(PyCmd { exe: "python3".into(), prefix: Vec::new() });
        cands.push(PyCmd { exe: "py".into(), prefix: vec!["-3".into()] });
    }
    let mut last_err = String::new();
    for py in cands {
        match run_py(&py, &["-c", "import libtorrent; print(libtorrent.__version__)"]).await {
            Ok(out) if out.status.success() => {
                let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
                wp_core::log_info!("BT", "libtorrent 核心就绪：{}（{}）", py.exe, ver);
                return Ok((py, script));
            }
            Ok(out) => {
                last_err = format!("{}：{}", py.exe, String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>());
            }
            Err(e) => last_err = e,
        }
    }
    Err(format!(
        "未找到可用 Python + libtorrent（{}）。请安装 Python 后执行 `python -m pip install libtorrent`，或在设置里填写 Python 路径；也可改用 aria2 BT。",
        last_err
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_libtorrent(
    inner: &Arc<BtInner>,
    id: &str,
    source: &str,
    save_dir: &Path,
    cancel: &Arc<AtomicBool>,
    dl: &DownloadConfig,
    py: &PyCmd,
    script: &Path,
    tracker_file: &Path,
    web_seeds: &[String],
) -> Result<Vec<PathBuf>> {
    let mut cmd = tokio::process::Command::new(&py.exe);
    cmd.args(&py.prefix);
    cmd.arg("-u").arg(script);
    cmd.arg("--source").arg(source);
    cmd.arg("--save-dir").arg(save_dir);
    if dl.bt_trackers && tracker_file.is_file() {
        cmd.arg("--trackers-file").arg(tracker_file);
    }
    cmd.arg("--listen-port").arg(dl.bt_listen_port.clamp(1024, 65535).to_string());
    cmd.arg("--max-peers").arg(dl.bt_max_peers.max(16).to_string());
    cmd.arg("--seed-time-min").arg(dl.bt_seed_time_min.to_string());
    for ws in web_seeds { cmd.arg("--web-seed").arg(ws); }
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| Error::other(format!("启动 libtorrent sidecar 失败：{e}")))?;
    let stdout = child.stdout.take().ok_or_else(|| Error::other("无法读取 libtorrent sidecar 输出"))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut done_seen = false;
    let mut last_err = String::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(Error::Canceled("用户取消 BT 下载".into()));
        }
        match tokio::time::timeout(Duration::from_millis(300), lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue; };
                let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                match ty {
                    "meta" => {
                        let total = v.get("total").and_then(|x| x.as_u64()).unwrap_or(0);
                        let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let mut fs = parse_files(save_dir, &v);
                        let primary = (!fs.is_empty()).then(|| pick_primary(&fs));
                        if !fs.is_empty() { files = fs.drain(..).collect(); }
                        inner.update(id, |t| {
                            if total > 0 { t.total = total; }
                            // 元数据里的 name 即使文件尚未落盘也应立即采用（修复 name 一直停留 initial_name 的问题）
                            if !name.trim().is_empty() { t.name = name; }
                            if let Some(p) = primary {
                                t.local_path = p.to_string_lossy().to_string();
                                t.files = files.iter().map(|p| p.to_string_lossy().to_string()).collect();
                            }
                        });
                    }
                    "status" => {
                        let done = v.get("done").and_then(|x| x.as_u64()).unwrap_or(0);
                        let total = v.get("total").and_then(|x| x.as_u64()).unwrap_or(0);
                        let rate = v.get("rate").and_then(|x| x.as_f64()).unwrap_or(0.0);
                        let peers = v.get("peers").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                        let seeds = v.get("seeds").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                        inner.update(id, |t| {
                            t.done = done; if total > 0 { t.total = total; } t.speed = rate; t.peers = peers; t.seeds = seeds;
                        });
                    }
                    "done" => {
                        let fs = parse_files(save_dir, &v);
                        if !fs.is_empty() { files = fs; }
                        done_seen = true;
                        last_err.clear();
                    }
                    "error" => {
                        last_err = v.get("message").and_then(|x| x.as_str()).unwrap_or("libtorrent sidecar 错误").to_string();
                    }
                    _ => {}
                }
            }
            Ok(Ok(None)) => {
                let st = child.wait().await.map_err(|e| Error::other(format!("等待 libtorrent sidecar 失败：{e}")))?;
                if done_seen {
                    return Ok(files);
                }
                if !last_err.is_empty() {
                    return Err(Error::other(last_err));
                }
                if st.success() {
                    let found = scan_files(save_dir);
                    if !found.is_empty() { return Ok(found); }
                }
                return Err(Error::other(format!("libtorrent sidecar 退出（{:?}）但未确认完成", st.code())));
            }
            Ok(Err(e)) => return Err(Error::other(format!("读取 libtorrent sidecar 输出失败：{e}"))),
            Err(_) => {
                if let Ok(Some(st)) = child.try_wait() {
                    // 给 stdout 的末尾行留一点时间
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                    while tokio::time::Instant::now() < deadline {
                        match tokio::time::timeout(Duration::from_millis(100), lines.next_line()).await {
                            Ok(Ok(Some(line))) => {
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                                    match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                                        "done" => { let fs = parse_files(save_dir, &v); if !fs.is_empty() { files = fs; } done_seen = true; }
                                        "error" => { last_err = v.get("message").and_then(|x| x.as_str()).unwrap_or("libtorrent sidecar 错误").into(); }
                                        _ => {}
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                    if done_seen { return Ok(files); }
                    if !last_err.is_empty() { return Err(Error::other(last_err)); }
                    if !st.success() { return Err(Error::other(format!("libtorrent sidecar 失败（退出码 {:?}）", st.code()))); }
                    let found = scan_files(save_dir);
                    return if found.is_empty() { Err(Error::other("sidecar 结束但未发现文件")) } else { Ok(found) };
                }
            }
        }
    }
}

fn parse_files(save_dir: &Path, v: &serde_json::Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(arr) = v.get("files").and_then(|x| x.as_array()) {
        for f in arr {
            let s = if let Some(s) = f.as_str() {
                s.to_string()
            } else if let Some(obj) = f.as_object() {
                let rel = obj.get("path").and_then(|x| x.as_str()).unwrap_or("");
                let size = obj.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
                if size == 0 && rel.is_empty() { continue; }
                rel.to_string()
            } else { continue; };
            if s.is_empty() { continue; }
            let p = Path::new(&s);
            let abs = if p.is_absolute() { p.to_path_buf() } else { save_dir.join(p) };
            if abs.is_file() { out.push(abs); }
        }
    }
    out
}

// ───────────────────────── aria2 BT ─────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_aria2_engine(
    inner: &Arc<BtInner>,
    id: &str,
    source: &str,
    save_dir: &Path,
    cancel: &Arc<AtomicBool>,
    dl: &DownloadConfig,
    data_dir: &Path,
    trackers: &[String],
) -> Result<Vec<PathBuf>> {
    let tool_dir = data_dir.join("工具").join("aria2");
    let aria2c = aria2::ensure_aria2(&tool_dir, &dl.aria2_path).await?;
    let opts = Aria2BtOptions {
        save_dir: save_dir.to_path_buf(),
        trackers: trackers.to_vec(),
        max_peers: dl.bt_max_peers,
        listen_port: dl.bt_listen_port,
        seed_time_min: dl.bt_seed_time_min,
        limit_bps: 0,
    };
    let inner2 = inner.clone(); let id2 = id.to_string();
    let on_progress = move |p: Aria2BtProgress| {
        inner2.update(&id2, |t| {
            t.done = p.done; if p.total > 0 { t.total = p.total; }
            t.speed = p.rate; t.peers = p.peers; t.seeds = p.seeds;
        });
    };
    let cancel2 = cancel.clone();
    let should_stop = move || cancel2.load(Ordering::Relaxed);
    let _ = inner; // 保留参数避免未来扩展警告
    aria2::run_aria2_bt(&aria2c, source, &opts, on_progress, should_stop).await?;
    Ok(scan_files(save_dir))
}

/// 递归扫描保存目录中的普通文件（排除控制/元数据/侧车）。
fn scan_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new(); let mut stack = vec![dir.to_path_buf()]; let mut seen = HashSet::new();
    while let Some(d) = stack.pop() {
        if !seen.insert(d.clone()) { continue; }
        let Ok(rd) = std::fs::read_dir(&d) else { continue; };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') { continue; }
            if name.ends_with(".aria2") || name.ends_with(".part") || name.ends_with(".torrent") || name.ends_with(".wpmeta.json") { continue; }
            if p.is_dir() { if name != "BT" { stack.push(p); } }
            else if p.is_file() { out.push(p); }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_prefers_media_and_largest() {
        let dir = std::env::temp_dir().join(format!("wp-bt-primary-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let a = dir.join("a.txt"); let b = dir.join("b.mp4"); let c = dir.join("c.mkv");
        let _ = std::fs::write(&a, b"hello"); let _ = std::fs::write(&b, vec![1u8; 10]); let _ = std::fs::write(&c, vec![2u8; 20]);
        assert_eq!(pick_primary(&[a.clone(), b.clone(), c.clone()]), c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_seeds_expand_ipfs_and_mirrors() {
        let mut dl = DownloadConfig::default();
        dl.mirror_urls = vec!["https://mirror.example/file.iso".into(), "ipfs://bafyabc".into(), "ftp://no".into()];
        dl.ipfs_gateway = "https://ipfs.io/ipfs/".into();
        let ws = build_web_seeds(&dl);
        assert!(ws.iter().any(|x| x.ends_with("mirror.example/file.iso")));
        assert!(ws.iter().any(|x| x == "https://ipfs.io/ipfs/bafyabc"));
        assert!(!ws.iter().any(|x| x.starts_with("ftp://")));
    }

    #[test]
    fn parse_aria2_summary() {
        let p = aria2::parse_aria2_bt_summary("[#c66a44 86MiB/758MiB(11%) CN:17 SD:12 DL:8.7MiB ETA:1m16s]").unwrap();
        assert_eq!(p.peers, 17); assert_eq!(p.seeds, 12); assert!((p.progress - 0.11).abs() < 0.001); assert!(p.total > 700 * 1024 * 1024);
    }
}
