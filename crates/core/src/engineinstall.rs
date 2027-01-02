//! 引擎的一键安装：下载归档 → 校验 SHA256 → 解压到托管目录 → 写安装记录。
//!
//! 托管目录固定为 `<配置目录>/managed/<引擎 id>/`，与配置目录下的
//! `engines/*.toml`（引擎声明）分开，避免两者互相覆盖。
//! 引擎启动时会优先在托管目录里找可执行文件，找不到再退回 PATH。

use crate::config::find_command;
use crate::types::{ArchiveFormat, EngineSpec, InstallSpec, ResolvedInstall};
use chrono::Utc;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast;

/// 安装记录文件名（放在每个引擎的安装目录里）。
const MARKER_FILE: &str = "verge-engine.json";
/// 托管目录名（相对于配置目录）。
const MANAGED_DIR: &str = "managed";

/// 托管目录的根路径（默认安装位置）。
pub fn managed_root(config_dir: &Path) -> PathBuf {
    config_dir.join(MANAGED_DIR)
}

/// 某个引擎的安装目录。
pub fn engine_dir(install_root: &Path, engine_id: &str) -> PathBuf {
    install_root.join(engine_id)
}

/// 目录占用的磁盘字节数（递归统计文件大小）。
pub fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total += dir_size(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

/// 一次安装的落地记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledEngine {
    pub engine_id: String,
    /// 安装的版本号（来自 TOML 的 version / tag）。
    pub version: String,
    /// 安装时间（RFC3339）。
    pub installed_at: String,
    /// 主程序在安装目录里的相对路径，如 "bin/tela.exe"。
    pub binary: String,
    /// 来源下载地址。
    pub source: String,
    /// 归档的 SHA256。
    pub sha256: String,
    /// 归档大小（字节）。
    pub size: u64,
}

/// 引擎当前的安装状态。
#[derive(Debug, Clone)]
pub enum InstallState {
    /// 没有正在进行的安装。
    Idle,
    /// 正在下载。
    Downloading { downloaded: u64, total: u64 },
    /// 正在校验 SHA256。
    Verifying,
    /// 正在解压。
    Extracting,
    /// 安装完成。
    Done,
    /// 安装失败。
    Failed { error: String },
}

impl InstallState {
    /// 是否是「进行中」的状态。
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            InstallState::Downloading { .. } | InstallState::Verifying | InstallState::Extracting
        )
    }

    /// 状态名（给前端用）。
    pub fn phase(&self) -> &'static str {
        match self {
            InstallState::Idle => "idle",
            InstallState::Downloading { .. } => "downloading",
            InstallState::Verifying => "verifying",
            InstallState::Extracting => "extracting",
            InstallState::Done => "done",
            InstallState::Failed { .. } => "failed",
        }
    }

    /// 已下载字节数。
    pub fn downloaded(&self) -> u64 {
        match self {
            InstallState::Downloading { downloaded, .. } => *downloaded,
            _ => 0,
        }
    }

    /// 归档总大小（服务器没给 Content-Length 时为 0）。
    pub fn total(&self) -> u64 {
        match self {
            InstallState::Downloading { total, .. } => *total,
            _ => 0,
        }
    }

    /// 失败原因。
    pub fn error(&self) -> Option<&str> {
        match self {
            InstallState::Failed { error } => Some(error),
            _ => None,
        }
    }
}

/// 安装状态变化事件，供 SSE 推送。
#[derive(Debug, Clone, Serialize)]
pub struct InstallEvent {
    pub engine_id: String,
    /// 状态名：idle / downloading / verifying / extracting / done / failed。
    pub phase: String,
    pub downloaded: u64,
    pub total: u64,
    pub message: String,
    pub error: Option<String>,
}

/// 读取某个引擎的安装记录。
pub fn read_installed(install_root: &Path, engine: &EngineSpec) -> Option<InstalledEngine> {
    let marker = engine_dir(install_root, &engine.id).join(MARKER_FILE);
    let text = std::fs::read_to_string(marker).ok()?;
    let mut info: InstalledEngine = serde_json::from_str(&text).ok()?;
    info.engine_id = engine.id.clone();
    Some(info)
}

/// 引擎可执行文件的候选文件名（Windows 补上常见扩展名）。
fn candidate_names(command: &str) -> Vec<String> {
    let cmd = command.trim();
    let mut names = vec![cmd.to_string()];
    #[cfg(windows)]
    {
        let lower = cmd.to_lowercase();
        if !lower.ends_with(".exe") && !lower.ends_with(".cmd") && !lower.ends_with(".bat") {
            names.push(format!("{cmd}.exe"));
            names.push(format!("{cmd}.cmd"));
            names.push(format!("{cmd}.bat"));
        }
    }
    names
}

/// 解析引擎可执行文件：先找 Verge 的安装目录，再退回 PATH。
pub fn resolve_binary(install_root: &Path, engine: &EngineSpec) -> Option<PathBuf> {
    let dir = engine_dir(install_root, &engine.id);
    if let Some(rel) = engine.install.as_ref().and_then(|s| s.binary.as_ref()) {
        let rel = rel.trim().replace('\\', "/");
        if !rel.is_empty() {
            let p = dir.join(&rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for name in candidate_names(&engine.command) {
        let p = dir.join(&name);
        if p.is_file() {
            return Some(p);
        }
    }
    find_command(&engine.command)
}

/// 引擎是否可用：安装目录里有可执行文件，或者 PATH 里能找到。
pub fn engine_available(install_root: &Path, engine: &EngineSpec) -> bool {
    resolve_binary(install_root, engine).is_some()
}

/// 引擎安装管理器：负责状态记录、进度推送和实际的安装流程。
pub struct InstallManager {
    config_dir: PathBuf,
    states: Mutex<HashMap<String, InstallState>>,
    running: Mutex<HashSet<String>>,
    events: broadcast::Sender<InstallEvent>,
}

impl InstallManager {
    pub fn new(config_dir: PathBuf) -> Arc<Self> {
        let (events, _) = broadcast::channel(64);
        Arc::new(Self {
            config_dir,
            states: Mutex::new(HashMap::new()),
            running: Mutex::new(HashSet::new()),
            events,
        })
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// 订阅安装事件。
    pub fn subscribe(&self) -> broadcast::Receiver<InstallEvent> {
        self.events.subscribe()
    }

    /// 当前状态；没有记录时是 Idle。
    pub fn state(&self, engine_id: &str) -> InstallState {
        self.states
            .lock()
            .unwrap()
            .get(engine_id)
            .cloned()
            .unwrap_or(InstallState::Idle)
    }

    /// 该引擎是否正在安装。
    pub fn is_running(&self, engine_id: &str) -> bool {
        self.running.lock().unwrap().contains(engine_id)
    }

    fn set_state(&self, engine_id: &str, state: InstallState, message: &str) {
        self.states
            .lock()
            .unwrap()
            .insert(engine_id.to_string(), state.clone());
        let _ = self.events.send(InstallEvent {
            engine_id: engine_id.to_string(),
            phase: state.phase().to_string(),
            downloaded: state.downloaded(),
            total: state.total(),
            message: message.to_string(),
            error: state.error().map(|s| s.to_string()),
        });
    }

    /// 执行安装。force 为 true 时即使版本相同也重新下载。
    /// install_root 是引擎的安装根目录（可由用户指定到别的磁盘）。
    pub async fn install(
        self: &Arc<Self>,
        engine: EngineSpec,
        force: bool,
        install_root: &Path,
    ) -> Result<InstalledEngine, String> {
        let spec = engine
            .install
            .clone()
            .ok_or_else(|| format!("引擎 {} 没有配置安装来源", engine.name))?;
        let engine_id = engine.id.clone();

        {
            let mut running = self.running.lock().unwrap();
            if !running.insert(engine_id.clone()) {
                return Err(format!("{} 正在安装中，请稍候", engine.name));
            }
        }
        let result = self.install_inner(&engine, &spec, force, install_root).await;
        self.running.lock().unwrap().remove(&engine_id);
        match result {
            Ok(info) => {
                self.set_state(
                    &engine_id,
                    InstallState::Done,
                    &format!("已安装 {} {}", engine.name, info.version),
                );
                Ok(info)
            }
            Err(err) => {
                self.set_state(&engine_id, InstallState::Failed { error: err.clone() }, &err);
                Err(err)
            }
        }
    }

    async fn install_inner(
        &self,
        engine: &EngineSpec,
        spec: &InstallSpec,
        force: bool,
        install_root: &Path,
    ) -> Result<InstalledEngine, String> {
        let engine_id = engine.id.clone();
        let resolved = spec.resolve().ok_or_else(|| {
            format!(
                "当前平台（{}）没有为引擎 {} 配置安装来源，请手动安装",
                crate::types::platform_key(),
                engine.name
            )
        })?;
        let version = resolved.version.clone();

        // 已经是目标版本且可执行文件在位，就不用重复下载。
        if !force {
            if let Some(info) = read_installed(install_root, engine) {
                if info.version == version && !version.is_empty() {
                    let dir = engine_dir(install_root, &engine_id);
                    if dir.join(&info.binary).is_file() {
                        return Ok(info);
                    }
                }
            }
        }

        let root = install_root.to_path_buf();
        std::fs::create_dir_all(&root).map_err(|e| format!("创建引擎目录失败：{e}"))?;
        let tmp = root.join(format!(".{engine_id}.download"));
        let _ = std::fs::remove_file(&tmp);

        let (sha256, size) = self.download(&engine_id, &resolved, &tmp).await?;
        self.set_state(&engine_id, InstallState::Verifying, "校验 SHA256…");
        if let Some(want) = resolved.sha256.as_ref().map(|s| s.trim().to_lowercase()) {
            if !want.is_empty() && want != sha256 {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!(
                    "校验失败：期望 SHA256 {}，实际 {}（下载的文件已丢弃）",
                    want, sha256
                ));
            }
        }
        tracing::info!(target: "engine", "引擎 {} 归档校验通过 sha256={}", engine_id, sha256);

        self.set_state(&engine_id, InstallState::Extracting, "解压中…");
        let staging = root.join(format!(".{engine_id}.staging"));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).map_err(|e| format!("创建临时目录失败：{e}"))?;

        let archive = std::fs::read(&tmp).map_err(|e| format!("读取下载文件失败：{e}"))?;
        let _ = std::fs::remove_file(&tmp);

        extract_archive(resolved.format, &archive, &staging)?;
        let located = locate_binary(
            &staging,
            resolved.binary.as_deref(),
            Some(engine.command.as_str()),
        )
        .ok_or_else(|| {
            format!(
                "归档里找不到主程序（{}），请确认引擎配置里的 binary 字段",
                resolved
                    .binary
                    .clone()
                    .unwrap_or_else(|| engine.command.clone())
            )
        })?;

        // 把真正的安装根搬到 <安装目录>/<引擎 id>，旧的先挪走再替换。
        let target = engine_dir(install_root, &engine_id);
        let backup = root.join(format!(".{engine_id}.old"));
        let _ = std::fs::remove_dir_all(&backup);
        if target.exists() {
            std::fs::rename(&target, &backup).map_err(|e| format!("替换旧安装目录失败：{e}"))?;
        }
        if let Err(err) = std::fs::rename(&located.root, &target) {
            // 换不回去就把旧目录恢复，避免引擎彻底不可用。
            let _ = std::fs::rename(&backup, &target);
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!("安装目录替换失败：{err}"));
        }
        let _ = std::fs::remove_dir_all(&backup);
        let _ = std::fs::remove_dir_all(&staging);

        let info = InstalledEngine {
            engine_id: engine_id.clone(),
            version: version.clone(),
            installed_at: Utc::now().to_rfc3339(),
            binary: located.rel.clone(),
            source: resolved.url.clone(),
            sha256,
            size,
        };
        let marker = target.join(MARKER_FILE);
        let text = serde_json::to_string_pretty(&info).map_err(|e| format!("序列化安装记录失败：{e}"))?;
        std::fs::write(&marker, text).map_err(|e| format!("写入安装记录失败：{e}"))?;

        // 装完立刻能用：可执行文件必须真的在位。
        if !target.join(&located.rel).is_file() {
            return Err(format!("安装后仍找不到主程序：{}", target.join(&located.rel).display()));
        }
        tracing::info!(target: "engine", "引擎 {} 安装完成 -> {}", engine_id, target.display());
        Ok(info)
    }

    /// 下载归档到本地，同时算 SHA256，并按进度推送状态。
    async fn download(
        &self,
        engine_id: &str,
        resolved: &ResolvedInstall,
        tmp: &Path,
    ) -> Result<(String, u64), String> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .user_agent("Verge/verge-core");
        if is_local_url(&resolved.url) {
            // 本机地址不走系统代理，避免代理把内网请求也带偏。
            builder = builder.no_proxy();
        }
        let client = builder.build().map_err(|e| format!("创建下载客户端失败：{e}"))?;
        let resp = client
            .get(&resolved.url)
            .send()
            .await
            .map_err(|e| format!("下载失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载失败：HTTP {}", resp.status().as_u16()));
        }
        let total = resp.content_length().unwrap_or(resolved.size.unwrap_or(0));
        self.set_state(
            engine_id,
            InstallState::Downloading {
                downloaded: 0,
                total,
            },
            "开始下载…",
        );

        let mut file = tokio::fs::File::create(tmp)
            .await
            .map_err(|e| format!("创建临时文件失败：{e}"))?;
        let mut stream = resp.bytes_stream();
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut last = Instant::now();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("下载中断：{e}"))?;
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("写入下载文件失败：{e}"))?;
            downloaded += chunk.len() as u64;
            if last.elapsed() >= Duration::from_millis(200) {
                self.set_state(
                    engine_id,
                    InstallState::Downloading { downloaded, total },
                    &format!("下载中 {downloaded}/{total}"),
                );
                last = Instant::now();
            }
        }
        file.flush().await.map_err(|e| format!("写入下载文件失败：{e}"))?;
        drop(file);

        self.set_state(
            engine_id,
            InstallState::Downloading { downloaded, total },
            "下载完成",
        );
        let digest = format!("{:x}", hasher.finalize());
        Ok((digest, downloaded))
    }
}

/// 把归档里的路径规整成安全的相对路径；含越界成分的返回 None。
fn safe_relative(name: &str) -> Option<PathBuf> {
    let normalized = name.replace('\\', "/");
    if !is_safe_relative(&normalized) {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 路径里是否含越界成分。
pub fn is_safe_relative(name: &str) -> bool {
    let normalized = name.replace('\\', "/");
    Path::new(&normalized)
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// 地址是不是本机地址（本机地址不应走系统代理）。
fn is_local_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("://127.0.0.1")
        || lower.contains("://localhost")
        || lower.contains("://[::1]")
        || lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
}

/// 解压归档到 staging 目录。
fn extract_archive(format: ArchiveFormat, data: &[u8], staging: &Path) -> Result<(), String> {
    match format {
        ArchiveFormat::Zip => {
            let cursor = std::io::Cursor::new(data);
            let mut archive =
                zip::ZipArchive::new(cursor).map_err(|e| format!("打开 zip 失败：{e}"))?;
            for i in 0..archive.len() {
                let mut entry = archive
                    .by_index(i)
                    .map_err(|e| format!("读取 zip 条目失败：{e}"))?;
                if entry.is_dir() {
                    continue;
                }
                let raw = match entry.name() {
                    Ok(name) => name.to_string(),
                    Err(err) => {
                        tracing::warn!(target: "engine", "跳过无法读取名字的 zip 条目：{err}");
                        continue;
                    }
                };
                let Some(rel) = safe_relative(&raw) else {
                    // 绝对路径或带 ../ 的条目直接跳过，避免写到目录外面。
                    tracing::warn!(target: "engine", "跳过不安全的 zip 条目：{raw}");
                    continue;
                };
                let out = staging.join(&rel);
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
                }
                let mut f = std::fs::File::create(&out).map_err(|e| format!("写入文件失败：{e}"))?;
                std::io::copy(&mut entry, &mut f).map_err(|e| format!("解压失败：{e}"))?;
            }
            Ok(())
        }
        ArchiveFormat::Raw => {
            let out = staging.join("engine.bin");
            std::fs::write(&out, data).map_err(|e| format!("写入文件失败：{e}"))?;
            Ok(())
        }
    }
}

/// 主程序在归档里的位置。
struct BinaryLocation {
    /// 安装根（会被整体搬到 managed/<id>）。
    root: PathBuf,
    /// 主程序相对安装根的路径。
    rel: String,
}

/// 在解出来的目录里找主程序。
fn locate_binary(
    staging: &Path,
    binary: Option<&str>,
    command: Option<&str>,
) -> Option<BinaryLocation> {
    let wanted = binary
        .map(|b| b.trim().replace('\\', "/"))
        .filter(|b| !b.is_empty());
    // 兜底用引擎命令名去找（Windows 下会补 .exe / .cmd）。
    let fallbacks: Vec<String> = command
        .map(|c| candidate_names(c))
        .unwrap_or_default()
        .into_iter()
        .filter(|n| !n.is_empty())
        .collect();

    // 1) 就按配置里的相对路径找。
    if let Some(w) = wanted.as_deref() {
        let p = staging.join(w);
        if p.is_file() {
            return Some(BinaryLocation {
                root: staging.to_path_buf(),
                rel: w.to_string(),
            });
        }
    }
    // 2) 归档里套了一层目录。
    if let Some(w) = wanted.as_deref() {
        if let Ok(entries) = std::fs::read_dir(staging) {
            for entry in entries.flatten() {
                let dir = entry.path();
                if dir.is_dir() {
                    let p = dir.join(w);
                    if p.is_file() {
                        return Some(BinaryLocation {
                            root: dir,
                            rel: w.to_string(),
                        });
                    }
                }
            }
        }
    }
    // 3) 兜底：按文件名全目录搜，找到就保留整棵目录树。
    let mut names: Vec<String> = Vec::new();
    if let Some(w) = wanted.as_deref() {
        if let Some(last) = w.rsplit('/').next() {
            names.push(last.to_string());
        }
    }
    for name in fallbacks {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    for name in names {
        if name.is_empty() {
            continue;
        }
        if let Some(found) = search_by_name(staging, &name, 0) {
            if let Ok(rel) = found.strip_prefix(staging) {
                return Some(BinaryLocation {
                    root: staging.to_path_buf(),
                    rel: rel.to_string_lossy().replace('\\', "/"),
                });
            }
        }
    }
    None
}

fn search_by_name(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    if depth > 4 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if entry.file_name().to_string_lossy().eq_ignore_ascii_case(name) {
                return Some(path);
            }
        } else if path.is_dir() {
            dirs.push(path);
        }
    }
    for d in dirs {
        if let Some(found) = search_by_name(&d, name, depth + 1) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PlatformInstall;

    #[test]
    fn 安装地址能拼出github下载链接() {
        let spec = InstallSpec {
            version: Some("0.1.101".into()),
            platforms: [(
                "windows-x86_64".to_string(),
                PlatformInstall {
                    repo: Some("Niko1221/Strata".into()),
                    tag: Some("v0.2.49".into()),
                    asset: Some("strata-control-{version}-windows-x86_64.zip".into()),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let resolved = spec.resolve();
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            let r = resolved.expect("windows 应能解析出安装来源");
            assert_eq!(
                r.url,
                "https://github.com/Niko1221/Strata/releases/download/v0.2.49/strata-control-0.1.101-windows-x86_64.zip"
            );
            assert_eq!(r.version, "0.1.101");
        }
    }

    #[test]
    fn 直接地址优先于仓库和标签() {
        let spec = InstallSpec {
            version: Some("1.0".into()),
            platforms: [(
                "windows-x86_64".to_string(),
                PlatformInstall {
                    repo: Some("a/b".into()),
                    tag: Some("v1".into()),
                    asset: Some("x.zip".into()),
                    url: Some("https://example.com/x.zip".into()),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            let r = spec.resolve().unwrap();
            assert_eq!(r.url, "https://example.com/x.zip");
        }
    }

    #[test]
    fn 没配置当前平台时解析失败() {
        let spec = InstallSpec {
            platforms: [(
                "plan9-x86_64".to_string(),
                PlatformInstall {
                    url: Some("https://example.com/x.zip".into()),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        assert!(spec.resolve().is_none());
    }

    #[test]
    fn 归档路径拒绝越界成分() {
        assert!(is_safe_relative("bin/tela.exe"));
        assert!(is_safe_relative("./bin/tela.exe"));
        assert!(!is_safe_relative("../evil.exe"));
        assert!(!is_safe_relative("/etc/passwd"));
        assert!(!is_safe_relative("C:/Windows/system32/cmd.exe"));
        assert!(!is_safe_relative("..\\evil.exe"));
        assert!(safe_relative("../evil.exe").is_none());
    }

    #[test]
    fn 找不到主程序时返回空() {
        let staging = std::env::temp_dir().join(format!("verge-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).unwrap();
        assert!(locate_binary(&staging, Some("bin/tela.exe"), None).is_none());
        let _ = std::fs::remove_dir_all(&staging);
    }

    #[test]
    fn 能按文件名兜底找到主程序() {
        let staging = std::env::temp_dir().join(format!("verge-locate2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(staging.join("inner/bin")).unwrap();
        std::fs::write(staging.join("inner/bin/tela.exe"), b"x").unwrap();
        let found = locate_binary(&staging, Some("bin/tela.exe"), None).unwrap();
        assert_eq!(found.rel, "bin/tela.exe");
        assert!(found.root.ends_with("inner"));
        let _ = std::fs::remove_dir_all(&staging);
    }

    #[test]
    fn 能按命令名兜底找到主程序() {
        let staging = std::env::temp_dir().join(format!("verge-locate3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(staging.join("bin")).unwrap();
        std::fs::write(staging.join("bin/strata"), b"x").unwrap();
        let found = locate_binary(&staging, None, Some("strata")).unwrap();
        assert_eq!(found.rel, "bin/strata");
        let _ = std::fs::remove_dir_all(&staging);
    }

    #[test]
    fn 归档里套了一层目录也能找到主程序() {
        let staging = std::env::temp_dir().join(format!("verge-locate4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(staging.join("strata-control-0.1.101/bin")).unwrap();
        std::fs::write(staging.join("strata-control-0.1.101/bin/strata.cmd"), b"x").unwrap();
        let found = locate_binary(&staging, Some("bin/strata.cmd"), None).unwrap();
        assert_eq!(found.rel, "bin/strata.cmd");
        assert!(found.root.ends_with("strata-control-0.1.101"));
        let _ = std::fs::remove_dir_all(&staging);
    }

    /// 打一个内存里的 zip：包含 bin/strata.cmd 与一个说明文件。
    fn make_zip() -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();
            writer
                .start_file("bin/strata.cmd", options)
                .expect("创建 zip 条目失败");
            std::io::Write::write_all(&mut writer, b"@echo off\r\necho hello\r\n")
                .expect("写入 zip 内容失败");
            writer
                .start_file("README.md", options)
                .expect("创建 zip 条目失败");
            std::io::Write::write_all(&mut writer, b"verge test").expect("写入 zip 内容失败");
            writer.finish().expect("结束 zip 失败");
        }
        buf.into_inner()
    }

    /// 起一个本地 HTTP 服务，返回 zip 字节。
    async fn serve_zip(data: Vec<u8>) -> String {
        let app = axum::Router::new().route(
            "/engine.zip",
            axum::routing::get(move || {
                let data = data.clone();
                async move { data }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}/engine.zip")
    }

    fn spec_for(url: &str, sha256: &str) -> EngineSpec {
        let mut platforms = std::collections::BTreeMap::new();
        platforms.insert(
            crate::types::platform_key(),
            crate::types::PlatformInstall {
                url: Some(url.to_string()),
                sha256: Some(sha256.to_string()),
                size: Some(0),
                ..Default::default()
            },
        );
        EngineSpec {
            id: "demo".into(),
            name: "Demo".into(),
            description: String::new(),
            capabilities: vec![],
            protocol: crate::types::Protocol::OpenAi,
            command: "strata".into(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            default_params: Default::default(),
            host: "127.0.0.1".into(),
            health_path: "/health".into(),
            ready_timeout_secs: 30,
            idle_timeout_secs: None,
            shared: false,
            docs_url: None,
            install: Some(InstallSpec {
                version: Some("1.0.0".into()),
                binary: Some("bin/strata.cmd".into()),
                notes: None,
                platforms,
                ..Default::default()
            }),
        }
    }

    #[tokio::test]
    async fn 能从本地服务安装引擎并落地到托管目录() {
        let data = make_zip();
        let sha = format!("{:x}", Sha256::digest(&data));
        let url = serve_zip(data).await;

        let dir = std::env::temp_dir().join(format!("verge-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let manager = InstallManager::new(dir.clone());
        let engine = spec_for(&url, &sha);
        let info = manager.install(engine.clone(), false, &dir).await.expect("安装失败");

        assert_eq!(info.version, "1.0.0");
        assert_eq!(info.binary, "bin/strata.cmd");
        let installed = engine_dir(&dir, "demo").join("bin/strata.cmd");
        assert!(installed.is_file(), "主程序应落在托管目录");
        assert!(engine_dir(&dir, "demo").join(MARKER_FILE).is_file(), "应写入安装记录");
        assert_eq!(
            resolve_binary(&dir, &engine).map(|p| p.display().to_string()),
            Some(installed.display().to_string())
        );
        assert!(matches!(manager.state("demo"), InstallState::Done));

        // 同版本再装一次应当直接复用，不重新下载。
        let again = manager.install(engine.clone(), false, &dir).await.expect("重复安装失败");
        assert_eq!(again.binary, info.binary);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 校验不通过时不安装任何东西() {
        let data = make_zip();
        let url = serve_zip(data).await;

        let dir = std::env::temp_dir().join(format!("verge-install-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let manager = InstallManager::new(dir.clone());
        let engine = spec_for(&url, &"00".repeat(32));
        let err = manager.install(engine.clone(), false, &dir).await.expect_err("应当失败");
        assert!(err.contains("校验失败"), "实际错误：{err}");
        assert!(!engine_dir(&dir, "demo").join("bin/strata.cmd").exists());
        assert!(matches!(manager.state("demo"), InstallState::Failed { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
