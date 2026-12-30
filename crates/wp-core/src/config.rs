//! 应用配置（持久化为 `数据/配置.json`）。
//!
//! 设计：
//! * 所有字段带默认值，旧配置缺字段可平滑升级；
//! * 网盘是**实例列表**（同一家网盘可以挂多个账号，每个实例独立凭证目录）；
//! * 中文 JSON 键保留给用户手工编辑友好？—— 不，Rust 版统一用英文键保持可维护性，
//!   UI 里全部显示中文。旧 V2 配置不兼容（这是重写，不是迁移器）。

use crate::model::DriveKind;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 一个网盘实例（账号）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveConfig {
    /// 全局唯一标识（任务库/界面导航都用它），如 `baidu`、`baidu_2`
    pub id: String,
    pub kind: DriveKind,
    /// 显示名
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 该实例的线程/并发数（0 = 用全局默认）
    #[serde(default)]
    pub threads: u32,
}

fn default_true() -> bool {
    true
}

impl DriveConfig {
    pub fn new(id: impl Into<String>, kind: DriveKind, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            name: name.into(),
            enabled: true,
            threads: 0,
        }
    }

    pub fn display_name(&self) -> String {
        if self.name.trim().is_empty() {
            self.kind.label().to_string()
        } else {
            self.name.clone()
        }
    }
}

/// 传输并发与重试参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferConfig {
    /// 小文件阈值（字节）：小于它的文件走高并发
    pub small_file_threshold: u64,
    /// 小文件并发
    pub small_file_concurrency: usize,
    /// 大文件并发
    pub large_file_concurrency: usize,
    /// 失败重试次数
    pub retry: u32,
    /// 重试退避基数（毫秒，指数退避）
    pub retry_backoff_ms: u64,
    /// 自适应并发：出错时降并发、稳定时回升
    pub adaptive: bool,
    /// 按实例覆盖并发上限（实例 id → 最大并发；缺省用网盘类型安全默认）
    #[serde(default)]
    pub instance_concurrency: std::collections::BTreeMap<String, usize>,
    /// 全局限速（字节/秒，0 = 不限）
    pub max_speed_bps: u64,
}

impl Default for TransferConfig {
    fn default() -> Self {
        Self {
            small_file_threshold: 8 * 1024 * 1024,
            small_file_concurrency: 16,
            large_file_concurrency: 3,
            retry: 3,
            retry_backoff_ms: 1500,
            adaptive: true,
            instance_concurrency: std::collections::BTreeMap::new(),
            max_speed_bps: 0,
        }
    }
}

/// 下载参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadConfig {
    /// 分段并发数
    pub segments: usize,
    /// 超过该大小才分段
    pub segment_threshold: u64,
    /// 断点续传
    pub resume: bool,
    /// 使用 aria2c 外部下载器加速普通 HTTP 直链（自动探测/下载 aria2c；失败自动回退内置下载器）
    #[serde(default = "default_aria2_enabled")]
    pub aria2: bool,
    /// aria2c 每服务器并发连接数（--split / --max-connection-per-server）
    #[serde(default = "default_aria2_connections")]
    pub aria2_connections: usize,
    /// aria2c 可执行文件路径（空 = 自动探测 / 首次使用时自动下载官方版）
    #[serde(default)]
    pub aria2_path: String,

    // ── 内容一致优先 / 合法替代来源（2026-12-21 研究落地）──
    /// 内容一致优先：下载/传输完成后自动计算 SHA-256/MD5/快速指纹、写 `.wpmeta.json` 侧车并记入内容索引；
    /// 任一校验失败或无法读取时把任务标失败，避免“看起来下载完成但内容不一致”。
    #[serde(default = "default_true")]
    pub content_first: bool,
    /// 官方开放镜像 / WebSeed：合法自备镜像 URL（`mirror_urls`，也支持 `ipfs://CID`）；
    /// BT 任务会作为 WebSeed 交给 libtorrent。不是公网盗版资源搜索。
    #[serde(default = "default_true")]
    pub legal_mirrors: bool,
    /// 其他网盘（夸克/光鸭/迅雷等）作为合法来源：控制“内容一致优先”场景下允许跨网盘同名/同大小候选。
    #[serde(default = "default_true")]
    pub legal_other_drives: bool,
    /// 内容寻址 / 混合 P2P：允许把 `ipfs://CID` 经 IPFS 网关转换，并可把 `mirror_urls` 作为 WebSeed。
    #[serde(default = "default_true")]
    pub legal_ipfs_webseed: bool,
    /// aria2 扩展 BT：`.torrent`/magnet 用 aria2c 下载（`--bt-tracker` 等）。
    #[serde(default = "default_true")]
    pub bt_aria2: bool,
    /// qBittorrent 无界面核心：直接用 libtorrent 薄封装（Python sidecar），优先于 aria2。
    #[serde(default = "default_true")]
    pub bt_libtorrent: bool,
    /// 自动从 XIU2/TrackersListCollection 获取并更新 trackers（best/all）。
    #[serde(default = "default_true")]
    pub bt_trackers: bool,
    /// tracker 列表档位：`all`（141 个）或 `best`（89 个）。
    #[serde(default = "default_trackers_mode")]
    pub bt_trackers_mode: String,
    /// tracker 自动更新周期（小时，最小 1）。
    #[serde(default = "default_trackers_update_hours")]
    pub bt_trackers_update_hours: u32,
    /// libtorrent/aria2 BT 最大 peers（默认 200）。
    #[serde(default = "default_bt_max_peers")]
    pub bt_max_peers: usize,
    /// BT 监听端口（默认 39800）。
    #[serde(default = "default_bt_listen_port")]
    pub bt_listen_port: u16,
    /// 完成后继续做种分钟数（0 = 完成后立即停止，不长期做种）。
    #[serde(default)]
    pub bt_seed_time_min: u32,
    /// libtorrent sidecar 使用的 Python（空 = 自动探测 python / py / WP_PYTHON）。
    #[serde(default)]
    pub bt_python: String,
    /// IPFS HTTP 网关（`ipfs://CID` 转换用）。
    #[serde(default = "default_ipfs_gateway")]
    pub ipfs_gateway: String,
    /// 合法镜像/WebSeed 列表（每行一个 URL；仅使用你有权分发的来源）。
    #[serde(default)]
    pub mirror_urls: Vec<String>,
    /// 秒传预检（实验，默认关）：跨盘到光鸭时先用源文件真实 MD5（如百度元数据 md5）询问光鸭库存；
    /// 命中(156)则 0 字节导入，未命中清理令牌并回退普通下载+上传。仅自有/授权内容。
    #[serde(default)]
    pub flash_precheck: bool,
}

fn default_aria2_enabled() -> bool {
    true
}

fn default_aria2_connections() -> usize {
    16
}

fn default_trackers_mode() -> String {
    "all".into()
}

fn default_trackers_update_hours() -> u32 {
    24
}

fn default_bt_max_peers() -> usize {
    200
}

fn default_bt_listen_port() -> u16 {
    39800
}

fn default_ipfs_gateway() -> String {
    "https://ipfs.io/ipfs/".into()
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            segments: 4,
            segment_threshold: 32 * 1024 * 1024,
            resume: true,
            aria2: true,
            aria2_connections: 16,
            aria2_path: String::new(),
            content_first: true,
            legal_mirrors: true,
            legal_other_drives: true,
            legal_ipfs_webseed: true,
            bt_aria2: true,
            bt_libtorrent: true,
            bt_trackers: true,
            bt_trackers_mode: default_trackers_mode(),
            bt_trackers_update_hours: default_trackers_update_hours(),
            bt_max_peers: default_bt_max_peers(),
            bt_listen_port: default_bt_listen_port(),
            bt_seed_time_min: 0,
            bt_python: String::new(),
            ipfs_gateway: default_ipfs_gateway(),
            mirror_urls: Vec::new(),
            flash_precheck: false,
        }
    }
}

/// 界面参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    /// 主题名（见 GUI 层 theme 模块）
    pub theme: String,
    /// 自定义中文/UI 字体路径（空 = 自动在系统里找）
    pub font_path: String,
    /// 上次选中的网盘标识
    #[serde(default)]
    pub last_drive: String,
    /// 上次窗口尺寸
    #[serde(default = "default_window_size")]
    pub window_size: [f32; 2],
    /// 是否显示左侧文字标签
    #[serde(default = "default_true")]
    pub sidebar_labels: bool,
    /// 日志页终端输出级别（调试/信息/警告/错误）
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// 文件列表排序：(字段, 是否倒序)
    #[serde(default)]
    pub sort: Option<(String, bool)>,
}

fn default_window_size() -> [f32; 2] {
    [1280.0, 800.0]
}

fn default_log_level() -> String {
    "info".into()
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "深蓝夜色".into(),
            font_path: String::new(),
            last_drive: String::new(),
            window_size: default_window_size(),
            sidebar_labels: true,
            log_level: default_log_level(),
            sort: None,
        }
    }
}

/// 上传前敏感词守卫参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardConfig {
    pub enabled: bool,
    /// 命中后的动作：warn / block / rename
    pub action: GuardAction,
    /// 命中提示（用户确认后才继续）——取消该选项时直接拦截
    pub allow_override: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardAction {
    /// 只警告，继续上传
    #[default]
    Warn,
    /// 拦截
    Block,
    /// 自动改名规避
    Rename,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            action: GuardAction::Warn,
            allow_override: true,
        }
    }
}

/// 全套应用配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub drives: Vec<DriveConfig>,
    pub transfer: TransferConfig,
    pub download: DownloadConfig,
    pub ui: UiConfig,
    pub guard: GuardConfig,
    /// 下载目录（空 = 数据目录/下载）
    pub download_dir: String,
    /// 上传前是否复制本地文件到缓存再传（保留失败文件）
    #[serde(default)]
    pub keep_failed_temp: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            drives: vec![
                DriveConfig::new("baidu", DriveKind::Baidu, "百度网盘"),
                DriveConfig::new("quark", DriveKind::Quark, "夸克网盘"),
                DriveConfig::new("guangya", DriveKind::Guangya, "光鸭云盘"),
                DriveConfig::new("xunlei", DriveKind::Xunlei, "迅雷云盘"),
                DriveConfig::new("unicom", DriveKind::Unicom, "联通云盘"),
                DriveConfig::new("yidong", DriveKind::Yidong, "移动云盘"),
                DriveConfig::new("feijipan", DriveKind::Feijipan, "小飞机网盘"),
                DriveConfig::new("pikpak", DriveKind::PikPak, "PikPak"),
                DriveConfig::new("gdrive", DriveKind::Gdrive, "谷歌云盘"),
                DriveConfig::new("pan123", DriveKind::Pan123, "123云盘"),
                DriveConfig::new("weiyun", DriveKind::Weiyun, "腾讯微云"),
                DriveConfig::new("ctfile", DriveKind::Ctfile, "城通网盘"),
                DriveConfig::new("mega", DriveKind::Mega, "Mega"),
                DriveConfig::new("alipan", DriveKind::Alipan, "阿里云盘"),
                DriveConfig::new("tianyi", DriveKind::Tianyi, "天翼云盘"),
                DriveConfig::new("onedrive", DriveKind::OneDrive, "OneDrive"),
                DriveConfig::new("uc", DriveKind::Uc, "UC网盘"),
                DriveConfig::new("local", DriveKind::Local, "本机"),
                DriveConfig::new("demo", DriveKind::Fake, "演示网盘"),
            ],
            transfer: TransferConfig::default(),
            download: DownloadConfig::default(),
            ui: UiConfig::default(),
            guard: GuardConfig::default(),
            download_dir: String::new(),
            keep_failed_temp: false,
        }
    }
}

impl AppConfig {
    /// 从文件加载；文件不存在或损坏时返回默认配置（并保留损坏文件备份）。
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<AppConfig>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    crate::log_warn!("配置", "配置.json 解析失败（{}），已备份并使用默认配置", e);
                    let bak = path.with_extension("json.bad");
                    let _ = std::fs::copy(path, bak);
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// 原子保存。
    pub fn save(&self, path: &Path) -> crate::Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        crate::paths::atomic_write(path, text.as_bytes())?;
        Ok(())
    }

    /// 按标识找网盘实例。
    pub fn drive(&self, id: &str) -> Option<&DriveConfig> {
        self.drives.iter().find(|d| d.id == id)
    }

    pub fn drive_mut(&mut self, id: &str) -> Option<&mut DriveConfig> {
        self.drives.iter_mut().find(|d| d.id == id)
    }

    /// 生成新实例标识：`baidu` → `baidu_2` → …
    pub fn gen_drive_id(&self, kind: DriveKind) -> String {
        let base = kind.slug();
        if self.drive(base).is_none() {
            return base.to_string();
        }
        let mut i = 2;
        loop {
            let cand = format!("{base}_{i}");
            if self.drive(&cand).is_none() {
                return cand;
            }
            i += 1;
        }
    }

    /// 当前有效的下载目录。
    pub fn resolved_download_dir(&self, paths: &crate::Paths) -> std::path::PathBuf {
        let d = self.download_dir.trim();
        if d.is_empty() {
            paths.download_dir()
        } else {
            let p = std::path::PathBuf::from(d);
            let _ = std::fs::create_dir_all(&p);
            p
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrip() {
        let cfg = AppConfig::default();
        let text = serde_json::to_string_pretty(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back.drives.len(), cfg.drives.len());
        assert_eq!(back.transfer.retry, 3);
    }

    #[test]
    fn missing_fields_use_defaults() {
        let cfg: AppConfig = serde_json::from_str(r#"{"drive":[]}"#).unwrap_or_default();
        assert_eq!(cfg.transfer.small_file_concurrency, 16);
    }

    #[test]
    fn gen_drive_id_increments() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.gen_drive_id(DriveKind::Baidu), "baidu_2");
        cfg.drives
            .push(DriveConfig::new("baidu_2", DriveKind::Baidu, "小号"));
        assert_eq!(cfg.gen_drive_id(DriveKind::Baidu), "baidu_3");
    }
}
