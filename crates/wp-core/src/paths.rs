//! 跨平台路径与数据目录。
//!
//! 绿色版优先：可执行文件旁边的 `数据/` 若可写就用它（U 盘 / 解压即用）；
//! 否则落到系统用户数据目录（Windows: `%APPDATA%/网盘管理V10`，
//! Linux: `~/.local/share/网盘管理V10`）。
//!
//! 可用环境变量 `WP_DATA_DIR` 强制指定数据目录（开发/测试用）；
//! 也可在可执行文件旁创建空文件 `portable` 强制绿色模式。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// 进程内串行化原子写：多任务并发刷新凭证（夸克滚动 `__puus`、百度 `bdstoken`）时
/// 避免临时文件互相覆盖、后完成的旧快照覆盖新快照。
static ATOMIC_WRITE_LOCK: Mutex<()> = Mutex::new(());
static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 数据目录集合。
#[derive(Debug, Clone)]
pub struct Paths {
    /// 数据根（配置 / 日志 / 账号凭证 / 任务库都在这下面）
    pub root: PathBuf,
    /// 可执行文件所在目录
    pub exe_dir: PathBuf,
    /// 是否绿色模式（数据在 exe 旁边）
    pub portable: bool,
}

impl Paths {
    /// 探测并创建数据目录。
    pub fn detect() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));

        // 1) 环境变量强制指定
        if let Ok(dir) = std::env::var("WP_DATA_DIR") {
            let dir = PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            return Self {
                root: dir,
                exe_dir,
                portable: false,
            };
        }

        // 2) 绿色模式：exe 旁边有 portable 文件，或已经存在「数据」目录
        let candidate = exe_dir.join("数据");
        let force_portable = exe_dir.join("portable").is_file();
        if force_portable || candidate.is_dir() {
            if std::fs::create_dir_all(&candidate).is_ok() && is_writable(&exe_dir) {
                return Self {
                    root: candidate,
                    exe_dir,
                    portable: true,
                };
            }
        }

        // 3) 系统用户数据目录
        let base = dirs::data_dir()
            .unwrap_or_else(|| exe_dir.clone())
            .join("网盘管理V10");
        let _ = std::fs::create_dir_all(&base);
        Self {
            root: base,
            exe_dir,
            portable: false,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("配置.json")
    }
    pub fn log_dir(&self) -> PathBuf {
        self.root.join("日志")
    }
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("缓存")
    }
    pub fn account_dir(&self) -> PathBuf {
        self.root.join("账号")
    }
    pub fn account_path(&self, drive_id: &str) -> PathBuf {
        self.account_dir().join(drive_id)
    }
    pub fn tasks_file(&self) -> PathBuf {
        self.root.join("任务.json")
    }
    pub fn sensitive_file(&self) -> PathBuf {
        self.root.join("敏感词.json")
    }
    pub fn download_dir(&self) -> PathBuf {
        let d = self.root.join("下载");
        let _ = std::fs::create_dir_all(&d);
        d
    }

    /// 确保标准子目录存在。
    pub fn ensure(&self) {
        for d in [
            self.log_dir(),
            self.cache_dir(),
            self.account_dir(),
            self.download_dir(),
        ] {
            let _ = std::fs::create_dir_all(d);
        }
    }

    /// 取（或生成）一个唯一的账号数据目录名，例如 `baidu`、`baidu_2`。
    pub fn unique_account_id(&self, base: &str, used: &[String]) -> String {
        if !used.iter().any(|x| x == base) {
            return base.to_string();
        }
        let mut i = 2;
        loop {
            let cand = format!("{base}_{i}");
            if !used.iter().any(|x| x == &cand) {
                return cand;
            }
            i += 1;
        }
    }
}

fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(".wp_write_test");
    match std::fs::write(&probe, b"1") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 原子写文件：先写同目录临时文件，再 rename 覆盖。
/// * 临时文件名唯一（隐藏名 + 文件名 + pid + 序号），并发写不会共用同一个 `.tmp`；
/// * 进程内互斥，避免并发快照乱序落盘；
/// * Windows 上 rename 目标已存在会失败，因此先删目标；失败时短暂重试，
///   仍失败才退化为直接写。
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let _guard = ATOMIC_WRITE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let base_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "wp-data".to_string());
    let tmp = path.with_file_name(format!(
        ".{base_name}.{}.{}.tmp",
        std::process::id(),
        seq
    ));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        use std::io::Write;
        f.write_all(data)?;
        f.flush()?;
        f.sync_all()?;
    }
    let mut last_err = None;
    for attempt in 0..5 {
        #[cfg(windows)]
        {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    // 文件可能被其它线程/扫描器短暂占用；稍后重试。
                }
            }
        }
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
    }
    let e = last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::Other, "原子写入重命名失败")
    });
    {
        // 跨设备 / 权限等极端情况：退化为直接写
        let _ = std::fs::remove_file(&tmp);
    }
    std::fs::write(path, data).map_err(|_| e)
}

/// 用系统默认程序打开目录/文件（跨平台，失败返回 err 文本）。
pub fn open_path(path: &Path) -> Result<(), String> {
    let p = path.to_string_lossy().to_string();
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &p])
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&p)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&p)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_concurrent_snapshots_are_whole() {
        let dir = std::env::temp_dir().join(format!(
            "wp-core-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("凭证.json");
        let mut handles = Vec::new();
        for i in 0..8u8 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                let payload = format!("{{\"v\":{i},\"pad\":\"{}\"}}", "x".repeat(4096));
                for _ in 0..20 {
                    atomic_write(&p, payload.as_bytes()).unwrap();
                }
                payload
            }));
        }
        let mut allowed: Vec<String> = Vec::new();
        for h in handles {
            allowed.push(h.join().unwrap());
        }
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(allowed.iter().any(|p| p == &got), "写入被并发破坏：{got}");
        for ent in std::fs::read_dir(&dir).unwrap() {
            let name = ent.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".tmp"), "残留临时文件：{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
