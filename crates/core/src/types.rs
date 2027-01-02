use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

/// 模型能力分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    Text,
    Image,
    Video,
    Audio,
    Embedding,
    Rerank,
    Spatial,
    Ocr,
}

impl Capability {
    pub fn label(self) -> &'static str {
        match self {
            Capability::Text => "文本",
            Capability::Image => "图像",
            Capability::Video => "视频",
            Capability::Audio => "音频",
            Capability::Embedding => "向量检索",
            Capability::Rerank => "重排",
            Capability::Spatial => "3D / 空间理解",
            Capability::Ocr => "OCR / 文档",
        }
    }
}

/// 引擎对外协议类型（用于展示与后续适配扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Protocol {
    #[default]
    #[serde(rename = "openai", alias = "open_ai")]
    OpenAi,
    #[serde(rename = "comfyui", alias = "comfy_ui")]
    ComfyUi,
    #[serde(rename = "custom")]
    Custom,
}

fn default_host() -> String {
    "127.0.0.1".into()
}

fn default_health_path() -> String {
    "/health".into()
}

fn default_ready_timeout() -> u64 {
    120
}

fn default_true() -> bool {
    true
}

fn default_vram_budget_mb() -> u64 {
    8192
}

fn default_idle_timeout() -> u64 {
    180
}

fn default_acquire_timeout() -> u64 {
    600
}

fn default_api_port() -> u16 {
    11435
}

/// 兼容 TOML 里写数字/布尔/字符串的参数表，统一转成字符串。
fn de_string_map<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<toml::Value>::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    if let Some(toml::Value::Table(table)) = value {
        for (k, v) in table {
            let s = match v {
                toml::Value::String(s) => s,
                toml::Value::Integer(i) => i.to_string(),
                toml::Value::Float(f) => f.to_string(),
                toml::Value::Boolean(b) => b.to_string(),
                other => other.to_string(),
            };
            out.insert(k, s);
        }
    }
    Ok(out)
}

/// 引擎安装包的格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    /// zip 压缩包。
    #[default]
    Zip,
    /// 单个可执行文件，直接下载不做解压。
    Raw,
}

/// 某个平台上的安装来源。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlatformInstall {
    /// GitHub 仓库，形如 "Niko1221/Strata"。
    #[serde(default)]
    pub repo: Option<String>,
    /// Release 标签，形如 "v0.2.49"。
    #[serde(default)]
    pub tag: Option<String>,
    /// 归档文件名，可用 {tag} / {version} 占位。
    #[serde(default)]
    pub asset: Option<String>,
    /// 直接下载地址；填了就优先于 repo/tag/asset。
    #[serde(default)]
    pub url: Option<String>,
    /// 归档的 SHA256（小写十六进制）；留空表示不做校验。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 归档大小（字节），仅用于展示预估体积。
    #[serde(default)]
    pub size: Option<u64>,
}

/// 引擎的安装来源（config/engines/*.toml 里的 [install] 段）。
///
/// 控制台据此在「引擎」页给出「安装」按钮：下载归档 → 校验 SHA256 →
/// 解压到 <配置目录>/managed/<引擎 id>/ → 写入安装记录。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InstallSpec {
    /// 版本号，用于展示和判断是否已是最新。
    #[serde(default)]
    pub version: Option<String>,
    /// 主程序在归档内的相对路径，如 "bin/tela.exe"。留空则按引擎 command 猜。
    #[serde(default)]
    pub binary: Option<String>,
    /// 归档格式，默认 zip。
    #[serde(default)]
    pub format: ArchiveFormat,
    /// 安装说明，鼠标悬停展示。
    #[serde(default)]
    pub notes: Option<String>,
    /// 各平台的安装来源，键形如 "windows-x86_64" / "linux-x86_64" / "macos-arm64"。
    #[serde(default)]
    pub platforms: BTreeMap<String, PlatformInstall>,
}

/// 把安装来源解析成当前平台可执行的一套参数。
#[derive(Debug, Clone)]
pub struct ResolvedInstall {
    pub url: String,
    pub version: String,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    pub binary: Option<String>,
    pub format: ArchiveFormat,
    pub notes: Option<String>,
}

/// 当前平台标识（如 "windows-x86_64"）。
pub fn platform_key() -> String {
    let os = std::env::consts::OS;
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    };
    format!("{os}-{arch}")
}

impl InstallSpec {
    /// 解析当前平台的安装来源；本平台没有配置时返回 None。
    pub fn resolve(&self) -> Option<ResolvedInstall> {
        let os = std::env::consts::OS;
        let plat = self
            .platforms
            .get(&platform_key())
            .or_else(|| self.platforms.get(os))?;
        let url = match plat.url.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(url) => url.to_string(),
            None => {
                let repo = plat.repo.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty())?;
                let asset = plat.asset.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty())?;
                let tag = plat
                    .tag
                    .as_ref()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("latest");
                let version = self.version.as_deref().unwrap_or_default();
                let asset = asset.replace("{tag}", tag).replace("{version}", version);
                format!(
                    "https://github.com/{}/releases/download/{}/{}",
                    repo.trim_end_matches('/'),
                    tag,
                    asset
                )
            }
        };
        Some(ResolvedInstall {
            url,
            version: self
                .version
                .as_ref()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .or_else(|| {
                    plat.tag
                        .as_ref()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
                .unwrap_or_default(),
            sha256: plat.sha256.clone(),
            size: plat.size,
            binary: self.binary.clone(),
            format: self.format,
            notes: self.notes.clone(),
        })
    }
}

/// 一个推理引擎的声明（config/engines/*.toml）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub protocol: Protocol,
    /// 可执行文件，写命令名（走 PATH 或 Verge 托管目录）或完整路径（支持 ~）。
    pub command: String,
    /// 启动参数模板，支持占位符 {host} {port} {model_path} {model_dir} {model_id} {model_name} {param.xxx}。
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 工作目录，部分引擎（如 ComfyUI）需要在源码目录启动。
    #[serde(default)]
    pub cwd: Option<String>,
    /// 引擎级默认参数，模型 params 可覆盖。
    #[serde(default, deserialize_with = "de_string_map")]
    pub default_params: BTreeMap<String, String>,
    #[serde(default = "default_host")]
    pub host: String,
    /// 就绪探针路径，留空则只探测端口连通。
    #[serde(default = "default_health_path")]
    pub health_path: String,
    #[serde(default = "default_ready_timeout")]
    pub ready_timeout_secs: u64,
    /// 空闲多久后自动释放 GPU，缺省用全局 settings.idle_timeout_secs。
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    /// 是否让该引擎下的所有模型共用同一个进程（如 ComfyUI、Xinference）。
    #[serde(default)]
    pub shared: bool,
    #[serde(default)]
    pub docs_url: Option<String>,
    /// 一键安装来源；留空表示该引擎不支持在控制台里安装。
    #[serde(default)]
    pub install: Option<InstallSpec>,
}

/// 一个模型条目（config/models.toml 的 [[models]]）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    pub name: String,
    pub engine: String,
    pub capability: Capability,
    /// 模型文件或目录，留空表示由引擎自行管理（如 ComfyUI 检查点目录）。
    #[serde(default)]
    pub path: String,
    /// 转发给引擎时把请求体里的 model 字段改写为该值（如 Xinference 的模型 UID）。
    #[serde(default)]
    pub engine_model: Option<String>,
    #[serde(default)]
    pub vram_mb: u64,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, deserialize_with = "de_string_map")]
    pub params: BTreeMap<String, String>,
    /// 追加到引擎启动参数末尾（例如 llama.cpp 的 --embeddings / --reranking）。
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// 全局调度设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// 显存预算（MB），模型预估显存超过该值时拒绝加载；0 表示不限制。
    #[serde(default = "default_vram_budget_mb")]
    pub vram_budget_mb: u64,
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u64,
    #[serde(default = "default_acquire_timeout")]
    pub acquire_timeout_secs: u64,
    #[serde(default = "default_api_port")]
    pub api_port: u16,
    /// 引擎安装目录：安装包下载到这里、解压后也留在这里。
    /// 留空表示用 <配置目录>/managed；相对路径按配置目录解析。
    #[serde(default)]
    pub install_dir: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            vram_budget_mb: default_vram_budget_mb(),
            idle_timeout_secs: default_idle_timeout(),
            acquire_timeout_secs: default_acquire_timeout(),
            api_port: default_api_port(),
            install_dir: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelsFile {
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub models: Vec<ModelSpec>,
}
