//! 运行实例识别：开发实例与安装实例使用不同的 API 端口。
//!
//! 判定顺序：
//! 1. 环境变量 `VERGE_INSTANCE` 显式指定（`dev` / `installed`）；
//! 2. 否则看可执行文件所在路径：装在 Program Files 或 `%LOCALAPPDATA%\Programs`
//!    下视为安装实例，否则视为开发实例。
//!
//! 两类实例**共用同一份模型清单**（配置目录不变），只是端口不同，
//! 这样你在开发时配好的模型，装好的应用里也能直接用。
//! 两个实例同时抢 GPU 由 `gpulock` 模块的跨进程锁兜底。

use std::path::{Path, PathBuf};

/// 开发实例默认端口。
pub const DEV_API_PORT: u16 = 11435;

/// 安装实例默认端口。
pub const INSTALLED_API_PORT: u16 = 11436;

/// 安装目录名（要和 tauri.conf.json 里的 productName 一致）。
const APP_DIR_NAME: &str = "verge";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceKind {
    /// 开发实例：源码目录里跑起来的 verged / verge-desktop。
    Dev,
    /// 安装实例：用户安装目录里的 Verge。
    Installed,
}

impl InstanceKind {
    /// 该实例的默认 API 端口。
    pub fn api_port(self) -> u16 {
        match self {
            InstanceKind::Dev => DEV_API_PORT,
            InstanceKind::Installed => INSTALLED_API_PORT,
        }
    }
}

/// 当前进程属于哪一类实例。
pub fn detect() -> InstanceKind {
    match std::env::var("VERGE_INSTANCE")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "installed" | "install" => return InstanceKind::Installed,
        "dev" | "development" => return InstanceKind::Dev,
        _ => {}
    }
    if exe_looks_installed() {
        InstanceKind::Installed
    } else {
        InstanceKind::Dev
    }
}

/// 可执行文件是否位于安装目录。
fn exe_looks_installed() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    looks_installed(&exe, local.as_deref())
}

/// 判断可执行文件是不是装在用户/系统的安装目录里：
/// - `Program Files` / `Program Files (x86)` 下；
/// - `%LOCALAPPDATA%\Programs\...` 下（NSIS 的当前用户安装目录）；
/// - `%LOCALAPPDATA%\<应用名>\...` 下（Tauri 默认的当前用户安装目录）。
pub fn looks_installed(exe: &Path, local_app_data: Option<&Path>) -> bool {
    let text = exe.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    if text.contains("\\program files\\")
        || text.contains("\\program files (x86)\\")
        || text.contains("\\programs\\")
    {
        return true;
    }
    let Some(local) = local_app_data else {
        return false;
    };
    // exe 正好放在 %LOCALAPPDATA%\<应用名>\ 下（目录名要和应用名一致）
    let Some(dir) = exe.parent() else {
        return false;
    };
    let under_local = dir
        .parent()
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        == Some(local.to_string_lossy().to_ascii_lowercase());
    let named = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        == Some(APP_DIR_NAME.to_string());
    under_local && named
}

/// 端口决策：用户在 models.toml 里显式写了别的端口就听用户的，
/// 否则按实例类型取默认值（写 11435 等于默认值，视为没写）。
pub fn resolve_api_port(configured: Option<u16>, instance: InstanceKind) -> u16 {
    match configured {
        Some(port) if port != DEV_API_PORT => port,
        _ => instance.api_port(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 显式端口优先() {
        assert_eq!(resolve_api_port(Some(15000), InstanceKind::Dev), 15000);
        assert_eq!(resolve_api_port(Some(15000), InstanceKind::Installed), 15000);
    }

    #[test]
    fn 默认端口按实例区分() {
        assert_eq!(resolve_api_port(None, InstanceKind::Dev), DEV_API_PORT);
        assert_eq!(resolve_api_port(None, InstanceKind::Installed), INSTALLED_API_PORT);
        // 与默认值相同视为未显式配置
        assert_eq!(resolve_api_port(Some(DEV_API_PORT), InstanceKind::Installed), INSTALLED_API_PORT);
    }

    #[test]
    fn 安装目录识别() {
        let local = PathBuf::from(r"C:\Users\dai25\AppData\Local");

        // 开发目录：不算安装
        assert!(!looks_installed(
            Path::new(r"D:\Product\verge\target\release\verge-desktop.exe"),
            Some(local.as_path())
        ));
        // Program Files：算安装
        assert!(looks_installed(
            Path::new(r"C:\Program Files\Verge\verge-desktop.exe"),
            Some(local.as_path())
        ));
        // %LOCALAPPDATA%\Programs\Verge：算安装
        assert!(looks_installed(
            Path::new(r"C:\Users\dai25\AppData\Local\Programs\Verge\verge-desktop.exe"),
            Some(local.as_path())
        ));
        // %LOCALAPPDATA%\Verge（Tauri 当前用户安装目录）：算安装
        assert!(looks_installed(
            Path::new(r"C:\Users\dai25\AppData\Local\Verge\verge-desktop.exe"),
            Some(local.as_path())
        ));
        // 别的用户目录下的应用：不算
        assert!(!looks_installed(
            Path::new(r"C:\Users\dai25\AppData\Local\Other\verge-desktop.exe"),
            Some(local.as_path())
        ));
    }
}
