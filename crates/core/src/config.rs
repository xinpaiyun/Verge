use crate::types::{EngineSpec, ModelSpec, ModelsFile, Settings};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 内置默认引擎配置（首次启动时释放到配置目录）。
pub const DEFAULT_ENGINE_FILES: &[(&str, &str)] = &[
    ("llama-cpp.toml", include_str!("../defaults/engines/llama-cpp.toml")),
    ("strata.toml", include_str!("../defaults/engines/strata.toml")),
    ("basalt.toml", include_str!("../defaults/engines/basalt.toml")),
    ("comfyui.toml", include_str!("../defaults/engines/comfyui.toml")),
    ("forge.toml", include_str!("../defaults/engines/forge.toml")),
    ("tela.toml", include_str!("../defaults/engines/tela.toml")),
    ("phobos-stream.toml", include_str!("../defaults/engines/phobos-stream.toml")),
    ("rapidspeech-cpp.toml", include_str!("../defaults/engines/rapidspeech-cpp.toml")),
    ("whisper-cpp.toml", include_str!("../defaults/engines/whisper-cpp.toml")),
    ("arioso.toml", include_str!("../defaults/engines/arioso.toml")),
    ("fastretrieval.toml", include_str!("../defaults/engines/fastretrieval.toml")),
    ("xinference.toml", include_str!("../defaults/engines/xinference.toml")),
    ("trellis2-cpp.toml", include_str!("../defaults/engines/trellis2-cpp.toml")),
    ("kimodo-cpp.toml", include_str!("../defaults/engines/kimodo-cpp.toml")),
    ("depth-anything-cpp.toml", include_str!("../defaults/engines/depth-anything-cpp.toml")),
    ("locate-anything-cpp.toml", include_str!("../defaults/engines/locate-anything-cpp.toml")),
    ("minicpm-ocr.toml", include_str!("../defaults/engines/minicpm-ocr.toml")),
    ("surya.toml", include_str!("../defaults/engines/surya.toml")),
];

pub const DEFAULT_MODELS_TOML: &str = include_str!("../defaults/models.toml");

/// 内存中的引擎 + 模型清单。
#[derive(Debug, Clone)]
pub struct Catalog {
    pub engines: Vec<EngineSpec>,
    pub models: Vec<ModelSpec>,
    pub settings: Settings,
    engine_index: HashMap<String, usize>,
    model_index: HashMap<String, usize>,
    alias_index: HashMap<String, usize>,
}

impl Catalog {
    pub fn engine(&self, id: &str) -> Option<&EngineSpec> {
        self.engine_index.get(id).map(|i| &self.engines[*i])
    }

    pub fn model(&self, id_or_alias: &str) -> Option<&ModelSpec> {
        if let Some(i) = self.model_index.get(id_or_alias) {
            return Some(&self.models[*i]);
        }
        let lower = id_or_alias.to_lowercase();
        if let Some(i) = self.alias_index.get(&lower) {
            return Some(&self.models[*i]);
        }
        self.models.iter().find(|m| m.id.to_lowercase() == lower)
    }

    pub fn resolve(&self, id_or_alias: &str) -> Option<(&ModelSpec, &EngineSpec)> {
        let model = self.model(id_or_alias)?;
        let engine = self.engine(&model.engine)?;
        Some((model, engine))
    }

    /// 实例键：shared 引擎按引擎复用同一个进程，否则每个模型一个进程。
    pub fn instance_key(model: &ModelSpec, engine: &EngineSpec) -> String {
        if engine.shared {
            format!("engine:{}", engine.id)
        } else {
            format!("model:{}", model.id)
        }
    }

    pub fn idle_timeout_for(&self, model: &ModelSpec, engine: &EngineSpec) -> u64 {
        model
            .idle_timeout_secs
            .or(engine.idle_timeout_secs)
            .unwrap_or(self.settings.idle_timeout_secs)
    }
}

/// 首次启动时释放默认配置；已存在的文件不会被覆盖。
pub fn seed_defaults(dir: &Path) -> Result<()> {
    let engines_dir = dir.join("engines");
    std::fs::create_dir_all(&engines_dir)
        .with_context(|| format!("创建配置目录失败: {}", engines_dir.display()))?;
    let has_engines = std::fs::read_dir(&engines_dir)
        .map(|mut it| it.next().is_some())
        .unwrap_or(false);
    if !has_engines {
        for (name, content) in DEFAULT_ENGINE_FILES {
            std::fs::write(engines_dir.join(name), content)
                .with_context(|| format!("写入默认引擎配置失败: {name}"))?;
        }
    }
    let models_path = dir.join("models.toml");
    if !models_path.exists() {
        std::fs::write(&models_path, DEFAULT_MODELS_TOML)
            .with_context(|| "写入默认 models.toml 失败")?;
    }
    Ok(())
}

pub fn load_catalog(dir: &Path) -> Result<Catalog> {
    seed_defaults(dir)?;
    let engines_dir = dir.join("engines");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&engines_dir)
        .with_context(|| format!("读取引擎配置目录失败: {}", engines_dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "toml").unwrap_or(false))
        .collect();
    files.sort();

    let mut engines = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file)?;
        let spec: EngineSpec = toml::from_str(&text)
            .with_context(|| format!("解析引擎配置失败: {}", file.display()))?;
        engines.push(spec);
    }

    let models_path = dir.join("models.toml");
    let models_text = std::fs::read_to_string(&models_path)
        .with_context(|| format!("读取模型配置失败: {}", models_path.display()))?;
    let models_file: ModelsFile =
        toml::from_str(&models_text).with_context(|| format!("解析模型配置失败: {}", models_path.display()))?;

    let mut engine_index = HashMap::new();
    for (i, e) in engines.iter().enumerate() {
        engine_index.insert(e.id.clone(), i);
    }
    let mut model_index = HashMap::new();
    let mut alias_index = HashMap::new();
    for (i, m) in models_file.models.iter().enumerate() {
        model_index.insert(m.id.clone(), i);
        for alias in &m.aliases {
            alias_index.insert(alias.to_lowercase(), i);
        }
    }

    Ok(Catalog {
        engines,
        models: models_file.models,
        settings: models_file.settings,
        engine_index,
        model_index,
        alias_index,
    })
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if input == "~" {
        return home_dir();
    }
    if let Some(rest) = input.strip_prefix("~/").or_else(|| input.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(input)
}

/// 在 PATH 中查找可执行文件（Windows 会补全 PATHEXT）。
pub fn find_command(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = expand_tilde(trimmed);
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.starts_with('~') {
        if expanded.is_file() {
            return Some(expanded);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let c = expanded.with_extension(ext);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
        .split(';')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(trimmed);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let lower = trimmed.to_lowercase();
            if !exts.iter().any(|e| lower.ends_with(e)) {
                for ext in &exts {
                    let c = dir.join(format!("{trimmed}{ext}"));
                    if c.is_file() {
                        return Some(c);
                    }
                }
            }
        }
    }
    None
}

/// 模型文件是否就绪（path 为空表示由引擎自行管理）。
pub fn model_file_ready(model: &ModelSpec) -> bool {
    if model.path.trim().is_empty() {
        return true;
    }
    expand_tilde(&model.path).exists()
}

/// 引擎是否已安装：可执行文件存在且工作目录（若配置）存在。
pub fn engine_available(engine: &EngineSpec) -> bool {
    if find_command(&engine.command).is_none() {
        return false;
    }
    if let Some(cwd) = engine.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return expand_tilde(cwd).is_dir();
    }
    true
}
