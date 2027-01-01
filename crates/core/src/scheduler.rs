use crate::config::{load_catalog, Catalog};
use crate::engine::{precheck, start_instance, RunningInstance};
use crate::logbuf::LogBuffer;
use crate::types::{EngineSpec, ModelSpec};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

#[derive(Debug)]
pub enum SchedulerError {
    ModelNotFound(String),
    EngineNotFound(String),
    NotAvailable(String),
    BudgetExceeded(String),
    StartFailed(String),
    Busy(String),
    Internal(String),
}

impl fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchedulerError::ModelNotFound(m) => write!(f, "模型不存在：{m}"),
            SchedulerError::EngineNotFound(m) => write!(f, "引擎不存在：{m}"),
            SchedulerError::NotAvailable(m) => write!(f, "模型不可用：{m}"),
            SchedulerError::BudgetExceeded(m) => write!(f, "{m}"),
            SchedulerError::StartFailed(m) => write!(f, "引擎启动失败：{m}"),
            SchedulerError::Busy(m) => write!(f, "{m}"),
            SchedulerError::Internal(m) => write!(f, "内部错误：{m}"),
        }
    }
}

impl std::error::Error for SchedulerError {}

/// 当前占用 GPU 的模型实例快照。
#[derive(Debug, Clone, Serialize)]
pub struct RunningInfo {
    pub key: String,
    pub model_id: String,
    pub model_name: String,
    pub engine_id: String,
    pub engine_name: String,
    pub port: u16,
    pub base_url: String,
    pub pid: u32,
    pub started_at: String,
    pub uptime_secs: u64,
    pub idle_secs: u64,
    pub idle_timeout_secs: u64,
    pub vram_mb: u64,
    pub shared: bool,
}

/// 一次请求持有的 GPU 租约；只要它存活，调度器就不会切走或停止当前引擎。
pub struct Lease {
    _guard: OwnedRwLockReadGuard<RuntimeState>,
    pub model_id: String,
    pub key: String,
    pub engine_id: String,
    pub base_url: String,
    pub engine_model: Option<String>,
}

struct RuntimeState {
    running: Option<RunningInstance>,
    last_logs: Option<(String, Arc<LogBuffer>)>,
}

struct Inner {
    catalog: RwLock<Catalog>,
    state: Arc<RwLock<RuntimeState>>,
    /// 正在启动中的模型 id（加载期间状态接口不阻塞）。
    loading: std::sync::Mutex<Option<String>>,
    config_dir: PathBuf,
}

/// 单卡（独占 GPU）模型调度器：
/// - 同一时刻只运行一个引擎进程；
/// - 同一模型的并发请求共享读锁，可并行转发；
/// - 请求其他模型时先停止旧引擎再启动新引擎；
/// - 空闲超过 idle_timeout 自动释放 GPU。
pub struct Scheduler {
    inner: Arc<Inner>,
}

impl Scheduler {
    pub async fn new(config_dir: PathBuf) -> anyhow::Result<Self> {
        let catalog = load_catalog(&config_dir)?;
        let inner = Arc::new(Inner {
            catalog: RwLock::new(catalog),
            state: Arc::new(RwLock::new(RuntimeState {
                running: None,
                last_logs: None,
            })),
            loading: std::sync::Mutex::new(None),
            config_dir,
        });
        let scheduler = Self { inner };
        scheduler.spawn_reaper();
        Ok(scheduler)
    }

    pub fn config_dir(&self) -> &PathBuf {
        &self.inner.config_dir
    }

    pub async fn catalog(&self) -> Catalog {
        self.inner.catalog.read().await.clone()
    }

    fn set_loading(&self, model_id: Option<&str>) {
        if let Ok(mut l) = self.inner.loading.lock() {
            *l = model_id.map(|s| s.to_string());
        }
    }

    /// 当前正在加载（启动引擎中）的模型 id。
    pub fn loading(&self) -> Option<String> {
        self.inner.loading.lock().ok().and_then(|l| l.clone())
    }

    pub async fn reload(&self) -> anyhow::Result<()> {
        let catalog = load_catalog(&self.inner.config_dir)?;
        *self.inner.catalog.write().await = catalog;
        Ok(())
    }

    fn spawn_reaper(&self) {
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                tick.tick().await;
                reap_once(&inner).await;
            }
        });
    }

    /// 获取某个模型的 GPU 租约：必要时停止旧引擎并启动新引擎。
    pub async fn acquire(&self, model_ref: &str) -> Result<Lease, SchedulerError> {
        let catalog = self.inner.catalog.read().await.clone();
        let (model, engine) = self.resolve(&catalog, model_ref)?;
        let key = Catalog::instance_key(&model, &engine);
        let acquire_timeout = Duration::from_secs(catalog.settings.acquire_timeout_secs.max(1));

        // 快路径：当前引擎正是所需模型，直接共享读锁
        {
            let guard = self.inner.state.clone().read_owned().await;
            if let Some(inst) = &guard.running {
                if inst.key == key {
                    inst.touch();
                    let base_url = inst.base_url.clone();
                    return Ok(Lease {
                        _guard: guard,
                        model_id: model.id.clone(),
                        key,
                        engine_id: engine.id.clone(),
                        base_url,
                        engine_model: model.engine_model.clone(),
                    });
                }
            }
        }

        // 需要切换：拿写锁（写锁排队时会阻塞新的同模型读请求，避免饥饿）
        let mut w = tokio::time::timeout(acquire_timeout, self.inner.state.clone().write_owned())
            .await
            .map_err(|_| {
                SchedulerError::Busy("等待 GPU 空闲超时，当前有其他模型正在处理请求".to_string())
            })?;

        let same = w
            .running
            .as_ref()
            .filter(|i| i.key == key)
            .map(|i| {
                i.touch();
                i.base_url.clone()
            });
        if let Some(base_url) = same {
            let guard = w.downgrade();
            return Ok(Lease {
                _guard: guard,
                model_id: model.id.clone(),
                key,
                engine_id: engine.id.clone(),
                base_url,
                engine_model: model.engine_model.clone(),
            });
        }

        precheck(&catalog, &model, &engine).map_err(map_start_err)?;
        if let Some(old) = w.running.take() {
            tracing::info!(target: "scheduler", "切换模型：停止 {}，释放 GPU", old.model_id);
            let logs = old.logs.clone();
            let old_model = old.model_id.clone();
            old.stop().await;
            w.last_logs = Some((old_model, logs));
        }

        self.set_loading(Some(&model.id));
        let started = start_instance(&catalog, &model, &engine).await;
        self.set_loading(None);
        let inst = started.map_err(map_start_err)?;
        let base_url = inst.base_url.clone();
        tracing::info!(target: "scheduler", "模型 {} 已就绪：{}", model.id, base_url);
        w.running = Some(inst);
        let guard = w.downgrade();
        Ok(Lease {
            _guard: guard,
            model_id: model.id.clone(),
            key,
            engine_id: engine.id.clone(),
            base_url,
            engine_model: model.engine_model.clone(),
        })
    }

    /// 手动加载（强制切换），用于控制台“加载”按钮。
    pub async fn load(&self, model_ref: &str) -> Result<RunningInfo, SchedulerError> {
        let catalog = self.inner.catalog.read().await.clone();
        let (model, engine) = self.resolve(&catalog, model_ref)?;
        let key = Catalog::instance_key(&model, &engine);
        let mut w = self.inner.state.clone().write_owned().await;
        if let Some(inst) = &w.running {
            if inst.key == key {
                inst.touch();
                return Ok(running_info_from(inst, &catalog));
            }
        }
        if let Some(old) = w.running.take() {
            tracing::info!(target: "scheduler", "切换模型：停止 {}，释放 GPU", old.model_id);
            let logs = old.logs.clone();
            let old_model = old.model_id.clone();
            old.stop().await;
            w.last_logs = Some((old_model, logs));
        }
        self.set_loading(Some(&model.id));
        let started = start_instance(&catalog, &model, &engine).await;
        self.set_loading(None);
        let inst = started.map_err(map_start_err)?;
        let info = running_info_from(&inst, &catalog);
        tracing::info!(target: "scheduler", "模型 {} 已就绪：{}", model.id, inst.base_url);
        w.running = Some(inst);
        Ok(info)
    }

    /// 卸载指定模型（若是当前运行实例）。返回是否真的停止了进程。
    pub async fn unload_model(&self, model_ref: &str) -> Result<bool, SchedulerError> {
        let catalog = self.inner.catalog.read().await.clone();
        let (model, engine) = self.resolve(&catalog, model_ref)?;
        let key = Catalog::instance_key(&model, &engine);
        let mut w = self.inner.state.clone().write_owned().await;
        if w.running.as_ref().map(|i| i.key == key).unwrap_or(false) {
            if let Some(old) = w.running.take() {
                let logs = old.logs.clone();
                let old_model = old.model_id.clone();
                old.stop().await;
                w.last_logs = Some((old_model, logs));
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// 停止某个引擎当前运行的进程。
    pub async fn stop_engine(&self, engine_id: &str) -> bool {
        let mut w = self.inner.state.clone().write_owned().await;
        if w.running.as_ref().map(|i| i.engine_id == engine_id).unwrap_or(false) {
            if let Some(old) = w.running.take() {
                let logs = old.logs.clone();
                let old_model = old.model_id.clone();
                old.stop().await;
                w.last_logs = Some((old_model, logs));
            }
            return true;
        }
        false
    }

    pub async fn shutdown(&self) {
        let mut w = self.inner.state.clone().write_owned().await;
        if let Some(old) = w.running.take() {
            let logs = old.logs.clone();
            let old_model = old.model_id.clone();
            old.stop().await;
            w.last_logs = Some((old_model, logs));
        }
    }

    pub async fn running_info(&self) -> Option<RunningInfo> {
        let catalog = self.inner.catalog.read().await.clone();
        // 加载/切换模型期间不阻塞状态查询，直接返回 None（由 loading 字段说明）
        let guard = self.inner.state.try_read().ok()?;
        guard
            .running
            .as_ref()
            .map(|inst| running_info_from(inst, &catalog))
    }

    /// 当前（或最近一次）引擎日志。
    pub async fn logs(&self) -> (Option<String>, Vec<String>) {
        let Ok(guard) = self.inner.state.try_read() else {
            return (None, Vec::new());
        };
        if let Some(inst) = &guard.running {
            return (Some(inst.model_id.clone()), inst.logs.lines());
        }
        if let Some((model_id, logs)) = &guard.last_logs {
            return (Some(model_id.clone()), logs.lines());
        }
        (None, Vec::new())
    }

    fn resolve(
        &self,
        catalog: &Catalog,
        model_ref: &str,
    ) -> Result<(ModelSpec, EngineSpec), SchedulerError> {
        let model = catalog
            .model(model_ref)
            .cloned()
            .ok_or_else(|| SchedulerError::ModelNotFound(model_ref.to_string()))?;
        let engine = catalog.engine(&model.engine).cloned().ok_or_else(|| {
            SchedulerError::EngineNotFound(format!(
                "模型 {} 指向的引擎 {} 不存在",
                model.id, model.engine
            ))
        })?;
        if !model.enabled {
            return Err(SchedulerError::NotAvailable(format!("模型 {} 已禁用", model.id)));
        }
        Ok((model, engine))
    }
}

fn map_start_err(msg: String) -> SchedulerError {
    if msg.starts_with("显存预算不足") {
        SchedulerError::BudgetExceeded(msg)
    } else if msg.starts_with("模型文件不存在") {
        SchedulerError::NotAvailable(msg)
    } else {
        SchedulerError::StartFailed(msg)
    }
}

fn running_info_from(inst: &RunningInstance, catalog: &Catalog) -> RunningInfo {
    let model = catalog.model(&inst.model_id);
    let engine = catalog.engine(&inst.engine_id);
    let idle_timeout_secs = match (model, engine) {
        (Some(m), Some(e)) => catalog.idle_timeout_for(m, e),
        _ => catalog.settings.idle_timeout_secs,
    };
    RunningInfo {
        key: inst.key.clone(),
        model_id: inst.model_id.clone(),
        model_name: model.map(|m| m.name.clone()).unwrap_or_else(|| inst.model_id.clone()),
        engine_id: inst.engine_id.clone(),
        engine_name: engine.map(|e| e.name.clone()).unwrap_or_else(|| inst.engine_id.clone()),
        port: inst.port,
        base_url: inst.base_url.clone(),
        pid: inst.pid,
        started_at: DateTime::<Utc>::from(inst.started_at).to_rfc3339_opts(SecondsFormat::Secs, true),
        uptime_secs: inst.started_instant.elapsed().as_secs(),
        idle_secs: inst.last_used_secs_ago(),
        idle_timeout_secs,
        vram_mb: model.map(|m| m.vram_mb).unwrap_or(0),
        shared: engine.map(|e| e.shared).unwrap_or(false),
    }
}

async fn reap_once(inner: &Arc<Inner>) {
    let Ok(mut w) = inner.state.try_write() else {
        // 有请求持有读锁（或正在切换），不回收
        return;
    };
    let Some(inst) = w.running.as_ref() else {
        return;
    };
    let timeout = {
        let catalog = inner.catalog.read().await;
        catalog
            .resolve(&inst.model_id)
            .map(|(m, e)| catalog.idle_timeout_for(m, e))
            .unwrap_or(catalog.settings.idle_timeout_secs)
    };
    if inst.last_used_secs_ago() >= timeout {
        if let Some(old) = w.running.take() {
            tracing::info!(
                target: "scheduler",
                "模型 {} 空闲超过 {} 秒，自动释放 GPU",
                old.model_id,
                timeout
            );
            let logs = old.logs.clone();
            let old_model = old.model_id.clone();
            old.stop().await;
            w.last_logs = Some((old_model, logs));
        }
    }
}
