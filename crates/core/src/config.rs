use crate::types::{EngineSpec, ModelSpec, ModelsFile, Settings};
use anyhow::{anyhow, Context, Result};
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

/// 旧版默认引擎模板里的标记。看到它就说明文件还是没动过的模板，可以安全升级。
const LEGACY_TEMPLATE_MARK: &str = "参考模板";

/// 记录每个默认引擎文件被释放时的哈希，用来判断用户有没有改过它。
/// 值为 `custom` 表示这个文件被用户改过，之后不再自动升级。
const SEED_STATE_FILE: &str = ".defaults.json";

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

/// 首次启动时释放默认配置。
///
/// - 缺失的默认引擎文件会被补上。
/// - 仍然是旧版模板（带「参考模板」标记）或用户没改过的文件，会自动升级到新版模板。
/// - 用户自己改过的文件保持原样，不会被覆盖。
pub fn seed_defaults(dir: &Path) -> Result<()> {
    let engines_dir = dir.join("engines");
    std::fs::create_dir_all(&engines_dir)
        .with_context(|| format!("创建配置目录失败: {}", engines_dir.display()))?;
    let state_path = engines_dir.join(SEED_STATE_FILE);
    let mut state: HashMap<String, String> = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let mut state_changed = false;

    for (name, content) in DEFAULT_ENGINE_FILES {
        let path = engines_dir.join(name);
        let new_hash = sha256_hex(content.as_bytes());
        let mut next_state = new_hash.clone();
        match std::fs::read_to_string(&path) {
            Err(_) => {
                std::fs::write(&path, content)
                    .with_context(|| format!("写入默认引擎配置失败: {name}"))?;
            }
            Ok(existing) => {
                let current_hash = sha256_hex(existing.as_bytes());
                if current_hash != new_hash {
                    let untouched = state.get(*name) == Some(&current_hash)
                        || existing.contains(LEGACY_TEMPLATE_MARK);
                    if untouched {
                        std::fs::write(&path, content)
                            .with_context(|| format!("升级默认引擎配置失败: {name}"))?;
                        tracing::info!(target: "config", "默认引擎配置已升级: {name}");
                    } else {
                        // 用户改过这份配置，之后不再自动覆盖。
                        next_state = "custom".to_string();
                    }
                }
            }
        }
        if state.get(*name) != Some(&next_state) {
            state.insert((*name).to_string(), next_state);
            state_changed = true;
        }
    }
    if state_changed {
        if let Ok(text) = serde_json::to_string_pretty(&state) {
            let _ = std::fs::write(&state_path, text);
        }
    }

    let models_path = dir.join("models.toml");
    if !models_path.exists() {
        std::fs::write(&models_path, DEFAULT_MODELS_TOML)
            .with_context(|| "写入默认 models.toml 失败")?;
    }
    Ok(())
}

/// 内存中的引擎 + 模型清单。
#[derive(Debug, Clone)]
pub struct Catalog {
    pub engines: Vec<EngineSpec>,
    pub models: Vec<ModelSpec>,
    pub settings: Settings,
    /// 配置文件所在目录。
    pub config_dir: PathBuf,
    /// 引擎安装根目录（可在 models.toml 的 [settings].install_dir 里改）。
    pub install_root: PathBuf,
    engine_index: HashMap<String, usize>,
    model_index: HashMap<String, usize>,
    alias_index: HashMap<String, usize>,
}

impl Catalog {
    pub fn engine(&self, id: &str) -> Option<&EngineSpec> {
        self.engine_index.get(id).map(|i| &self.engines[*i])
    }

    /// 解析引擎可执行文件：优先 Verge 安装目录，其次系统 PATH。
    pub fn resolve_command(&self, engine: &EngineSpec) -> Option<PathBuf> {
        crate::engineinstall::resolve_binary(&self.install_root, engine)
    }

    /// 引擎是否可用（安装目录或 PATH 里能找到可执行文件，且工作目录存在）。
    pub fn engine_available(&self, engine: &EngineSpec) -> bool {
        if self.resolve_command(engine).is_none() {
            return false;
        }
        if let Some(cwd) = engine.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return expand_tilde(&self.resolve_cwd(engine, cwd)).is_dir();
        }
        true
    }

    /// 把工作目录里的 `{install_dir}` 换成该引擎的安装目录，和渲染参数时保持一致。
    pub fn resolve_cwd(&self, engine: &EngineSpec, cwd: &str) -> String {
        let dir = crate::engineinstall::engine_dir(&self.install_root, &engine.id);
        cwd.replace("{install_dir}", &dir.display().to_string())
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

    let install_root = resolve_install_root(dir, &models_file.settings);
    Ok(Catalog {
        engines,
        models: models_file.models,
        settings: models_file.settings,
        config_dir: dir.to_path_buf(),
        install_root,
        engine_index,
        model_index,
        alias_index,
    })
}

/// 引擎安装根目录：models.toml 里的 settings.install_dir 优先，
/// 留空则用 <配置目录>/managed；相对路径按配置目录解析。
pub fn resolve_install_root(config_dir: &Path, settings: &Settings) -> PathBuf {
    match settings
        .install_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let expanded = expand_tilde(raw);
            if expanded.is_absolute() {
                expanded
            } else {
                config_dir.join(expanded)
            }
        }
        None => crate::engineinstall::managed_root(config_dir),
    }
}

/// 改写 models.toml 里 [settings] 段的某个键，尽量保留文件里的注释与排版。
pub fn update_settings_field(models_path: &Path, key: &str, value: &str) -> Result<()> {
    let text = std::fs::read_to_string(models_path)
        .with_context(|| format!("读取模型配置失败: {}", models_path.display()))?;
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();

    // 找到 [settings] 段
    let section_start = lines
        .iter()
        .position(|l| l.trim() == "[settings]")
        .ok_or_else(|| anyhow!("models.toml 里没有 [settings] 段"))?;
    let section_end = lines
        .iter()
        .enumerate()
        .skip(section_start + 1)
        .find(|(_, l)| l.trim_start().starts_with('['))
        .map(|(i, _)| i)
        .unwrap_or(lines.len());

    let quoted = format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""));
    let new_line = format!("{key} = {quoted}");
    let existing = lines[section_start + 1..section_end]
        .iter()
        .position(|l| l.split('=').next().map(|k| k.trim() == key).unwrap_or(false));

    match existing {
        Some(offset) => lines[section_start + 1 + offset] = new_line,
        None => {
            // 插到本段最后一个键之后，别落到下一段的注释里。
            let last_key = lines[section_start + 1..section_end]
                .iter()
                .rposition(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.starts_with('#') && t.contains('=')
                });
            let at = match last_key {
                Some(i) => section_start + 1 + i + 1,
                None => section_start + 1,
            };
            lines.insert(at.min(lines.len()), new_line);
        }
    }

    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    std::fs::write(models_path, out)
        .with_context(|| format!("写入模型配置失败: {}", models_path.display()))?;
    Ok(())
}

/// 从 models.toml 的 [settings] 段里删掉某个键。
pub fn remove_settings_field(models_path: &Path, key: &str) -> Result<()> {
    let text = std::fs::read_to_string(models_path)
        .with_context(|| format!("读取模型配置失败: {}", models_path.display()))?;
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();

    let section_start = lines
        .iter()
        .position(|l| l.trim() == "[settings]")
        .ok_or_else(|| anyhow!("models.toml 里没有 [settings] 段"))?;
    let section_end = lines
        .iter()
        .enumerate()
        .skip(section_start + 1)
        .find(|(_, l)| l.trim_start().starts_with('['))
        .map(|(i, _)| i)
        .unwrap_or(lines.len());

    let existing = lines[section_start + 1..section_end]
        .iter()
        .position(|l| l.split('=').next().map(|k| k.trim() == key).unwrap_or(false));
    if let Some(offset) = existing {
        lines.remove(section_start + 1 + offset);
    }

    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    std::fs::write(models_path, out)
        .with_context(|| format!("写入模型配置失败: {}", models_path.display()))?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 旧模板会升级而用户改过的文件不动() {
        let dir = std::env::temp_dir().join(format!("verge-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("engines")).unwrap();
        // 模拟旧版释放的模板
        std::fs::write(
            dir.join("engines/strata.toml"),
            "# Strata：文本推理引擎（参考模板，请把 command / args 改成实际启动方式）\nid = \"strata\"\nname = \"Strata\"\n",
        )
        .unwrap();
        // 用户自己改过的配置
        std::fs::write(
            dir.join("engines/tela.toml"),
            "id = \"tela\"\nname = \"我的 Tela\"\ncommand = \"my-tela\"\n",
        )
        .unwrap();

        seed_defaults(&dir).unwrap();

        let strata = std::fs::read_to_string(dir.join("engines/strata.toml")).unwrap();
        assert!(strata.contains("[install]"), "旧模板应被升级到新版");
        let tela = std::fs::read_to_string(dir.join("engines/tela.toml")).unwrap();
        assert!(tela.contains("我的 Tela"), "用户改过的文件不能被覆盖");
        assert!(!tela.contains("[install]"), "用户改过的文件不能被覆盖");

        // 再跑一次也不能动用户的文件。
        seed_defaults(&dir).unwrap();
        let tela = std::fs::read_to_string(dir.join("engines/tela.toml")).unwrap();
        assert!(tela.contains("我的 Tela"), "重复释放也不能覆盖用户配置");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 缺失的默认引擎文件会被补上() {
        let dir = std::env::temp_dir().join(format!("verge-seed2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        seed_defaults(&dir).unwrap();
        for (name, _) in DEFAULT_ENGINE_FILES {
            assert!(
                dir.join("engines").join(name).is_file(),
                "默认引擎文件应被释放: {name}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 安装目录可以自定义且相对路径按配置目录解析() {
        let dir = std::env::temp_dir().join(format!("verge-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut settings = Settings::default();
        assert_eq!(
            resolve_install_root(&dir, &settings),
            dir.join("managed"),
            "默认用配置目录下的 managed"
        );

        settings.install_dir = Some("D:/AI/engines".into());
        assert_eq!(
            resolve_install_root(&dir, &settings),
            PathBuf::from("D:/AI/engines"),
            "绝对路径直接使用"
        );

        settings.install_dir = Some("engines".into());
        assert_eq!(
            resolve_install_root(&dir, &settings),
            dir.join("engines"),
            "相对路径按配置目录解析"
        );

        settings.install_dir = Some("   ".into());
        assert_eq!(
            resolve_install_root(&dir, &settings),
            dir.join("managed"),
            "空白字符串等同没设置"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 改安装目录只动设置段不影响别的内容() {
        let dir = std::env::temp_dir().join(format!("verge-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let models_path = dir.join("models.toml");
        std::fs::write(
            &models_path,
            "# 顶部注释\n[settings]\napi_port = 11435\n\n# 模型列表\n[[models]]\nid = \"a\"\n",
        )
        .unwrap();

        update_settings_field(&models_path, "install_dir", "D:/AI/engines").unwrap();
        let text = std::fs::read_to_string(&models_path).unwrap();
        assert!(text.contains("install_dir = \"D:/AI/engines\""), "实际内容：{text}");
        assert!(text.contains("# 顶部注释"), "注释应保留");
        assert!(text.contains("api_port = 11435"), "别的设置应保留");
        assert!(text.contains("[[models]]"), "模型段应保留");

        // 再改一次是替换而不是追加。
        update_settings_field(&models_path, "install_dir", "E:/other").unwrap();
        let text = std::fs::read_to_string(&models_path).unwrap();
        assert_eq!(text.matches("install_dir").count(), 1, "不应重复写入");

        // 删掉这个键后回到默认值，其它内容还在。
        remove_settings_field(&models_path, "install_dir").unwrap();
        let text = std::fs::read_to_string(&models_path).unwrap();
        assert!(!text.contains("install_dir"), "键应被删掉：{text}");
        assert!(text.contains("api_port = 11435"), "别的设置应保留");
        assert!(text.contains("[[models]]"), "模型段应保留");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 装好之后带占位符的工作目录才算可用() {
        let dir = std::env::temp_dir().join(format!("verge-avail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        seed_defaults(&dir).unwrap();

        std::fs::write(
            dir.join("engines").join("demo.toml"),
            "id = \"demo\"\nname = \"Demo\"\ncommand = \"demo\"\ncwd = \"{install_dir}\"\n\n[install]\nversion = \"1.0.0\"\nbinary = \"bin/demo.exe\"\n",
        )
        .unwrap();

        let catalog = load_catalog(&dir).unwrap();
        let engine = catalog.engine("demo").expect("应能读到 demo 引擎");
        assert!(
            !catalog.engine_available(engine),
            "还没装的时候不应该可用"
        );

        // 装完之后：主程序和 {install_dir} 指向的工作目录都存在。
        let root = crate::engineinstall::engine_dir(&catalog.install_root, "demo");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin").join("demo.exe"), b"x").unwrap();
        assert!(
            catalog.engine_available(engine),
            "装好之后应该可用，实际目录：{}",
            root.display()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
