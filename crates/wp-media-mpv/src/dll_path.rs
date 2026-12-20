//! Windows 进程级 DLL 搜索路径注册（随包「播放器运行时」）。
//!
//! 发行包把 libmpv 及其依赖（FFmpeg/libass/libplacebo、ANGLE 的 libEGL/libGLESv2）
//! 统一放在 `<exe目录>\播放器运行时\`。Windows 加载 `播放器运行时\libmpv-2.dll` 时
//! **不会**自动搜索该子目录去找它的依赖 DLL（默认只搜 exe 目录、System32、PATH），
//! 于是 dlopen 报「找不到指定的模块」→ 真实引擎初始化失败 → GUI 回退演示引擎
//! （用户看到的就是「不管点什么视频都只播演示画面」）。
//!
//! 这里在进程启动早期调用 `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)`
//! + `AddDllDirectory(<exe>\播放器运行时)`，把随包运行时目录注册进进程搜索路径；
//! 不修改全局 PATH，不影响其他进程。必须在创建 GL 上下文（eframe/glutin）之前调用，
//! 这样 glutin 按名字加载 ANGLE 的 `libEGL.dll` 也能命中随包目录。
//!
//! 注意：`docs/PLAYER_WINDOWS_ANGLE.md`、打包脚本生成的 `LOAD-ORDER.txt` 早就写明了
//! 「应用启动时必须把 播放器运行时 注册进进程搜索路径」，但此前只有文档/脚本，没有
//! 对应的应用代码；本模块补上这一步。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS`：应用目录 + 用户目录（AddDllDirectory）+ System32。
const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
    fn AddDllDirectory(new_directory: *const u16) -> *mut core::ffi::c_void;
}

/// 纯函数：按优先级给出要注册的 DLL 目录（不访问文件系统/环境变量）。
///
/// 1. `WP_MPV_LIB` 指向的动态库所在目录（开发调试时可覆盖随包运行时）；
/// 2. `<exe>\播放器运行时`（随包运行时：libmpv + 依赖 + ANGLE 都在这里）；
/// 3. `<exe>\播放器运行时\lib`（兼容 Linux 同款 lib/ 子目录布局）。
pub fn candidate_dll_dirs(exe_dir: &Path, wp_mpv_lib: Option<&str>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(lib) = wp_mpv_lib.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(parent) = Path::new(lib).parent() {
            if !parent.as_os_str().is_empty() {
                push(parent.to_path_buf());
            }
        }
    }
    let rt = exe_dir.join(super::RUNTIME_DIR_NAME);
    push(rt.clone());
    push(rt.join("lib"));
    out
}

fn wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// 进程内只做一次：设置默认搜索目录并注册随包运行时目录。
///
/// 返回**实际成功注册**的目录（诊断/测试用）。重复调用返回首次结果。
/// 在非 Windows 平台由 [`super::init_runtime_dll_dirs`] 提供空实现。
pub fn init_runtime_dll_dirs() -> Vec<PathBuf> {
    static REGISTERED: OnceLock<Vec<PathBuf>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_default();
            let env_val = std::env::var("WP_MPV_LIB").ok();
            let candidates = candidate_dll_dirs(&exe_dir, env_val.as_deref());
            let mut registered: Vec<PathBuf> = Vec::new();
            // SAFETY: kernel32 的进程级设置调用，无指针参数；返回值只用于诊断。
            let ok = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) };
            if ok == 0 {
                wp_core::log_warn!(
                    "播放器",
                    "SetDefaultDllDirectories 失败（{}），继续尝试 AddDllDirectory",
                    std::io::Error::last_os_error()
                );
            }
            for dir in candidates {
                if !dir.is_dir() {
                    continue;
                }
                let wide = wide_null(dir.as_os_str());
                // SAFETY: wide 以 NUL 结尾，仅在调用期间借用。
                let cookie = unsafe { AddDllDirectory(wide.as_ptr()) };
                if cookie.is_null() {
                    wp_core::log_warn!(
                        "播放器",
                        "AddDllDirectory 失败（{}）：{}",
                        std::io::Error::last_os_error(),
                        dir.display()
                    );
                } else {
                    registered.push(dir);
                }
            }
            if !registered.is_empty() {
                wp_core::log_info!(
                    "播放器",
                    "已注册 Windows DLL 搜索目录：{}",
                    registered
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join("；")
                );
            }
            registered
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_put_env_dir_first_then_bundled_runtime_and_lib() {
        let exe = Path::new(r"D:\apps\网盘管理");
        let dirs = candidate_dll_dirs(exe, Some(r"E:\dev\mpv\libmpv-2.dll"));
        assert_eq!(dirs[0], PathBuf::from(r"E:\dev\mpv"));
        assert_eq!(dirs[1], exe.join("播放器运行时"));
        assert_eq!(dirs[2], exe.join("播放器运行时").join("lib"));
    }

    #[test]
    fn candidates_without_env_prefer_bundled_runtime() {
        let exe = Path::new(r"D:\apps\网盘管理");
        let dirs = candidate_dll_dirs(exe, None);
        assert_eq!(dirs[0], exe.join("播放器运行时"));
        assert_eq!(dirs.len(), 2);
        // 显式空串 / 空白按未设置处理
        assert_eq!(candidate_dll_dirs(exe, Some("  ")), dirs);
    }

    #[test]
    fn candidates_dedupe_when_env_points_into_bundled_runtime() {
        let exe = Path::new(r"D:\apps\网盘管理");
        let rt = exe.join("播放器运行时");
        let env_lib = rt.join("libmpv-2.dll");
        let dirs = candidate_dll_dirs(exe, Some(env_lib.to_string_lossy().as_ref()));
        assert_eq!(dirs, vec![rt.clone(), rt.join("lib")]);
    }
}
