use crate::config::{load_catalog, Catalog};
use crate::engine::{precheck, start_instance, RunningInstance};
use crate::logbuf::LogBuffer;
use crate::types::{EngineSpec, ModelSpec};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify, OwnedRwLockReadGuard, RwLock};

#[derive(Debug)]
pub enum SchedulerError {
    ModelNotFound(String),
    EngineNotFound(String),
    NotAvailable(String),
    BudgetExceeded(String),
    StartFailed(String),
    Busy(String),
    Cancelled(String),
    GpuBusy(String),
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
            SchedulerError::Cancelled(m) => write!(f, "{m}"),
            SchedulerError::GpuBusy(m) => write!(f, "{m}"),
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

/// 等待 GPU 的请求快照。
#[derive(Debug, Clone, Serialize)]
pub struct WaiterInfo {
    /// 等待者编号，可用于取消。
    pub id: u64,
    pub model_id: String,
    pub model_name: String,
    /// 已等待秒数。
    pub waiting_secs: u64,
    /// 队列位置，1 为队首。
    pub position: usize,
    /// 是否为队首（正在等待或执行切换）。
    pub active: bool,
}

/// 调度状态变化事件，供 SSE 推送。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SchedulerEvent {
    /// 运行中的模型或加载状态发生变化。
    Running {
        running: Option<RunningInfo>,
        loading: Option<String>,
    },
    /// 等待队列发生变化。
    Queue { waiters: Vec<WaiterInfo> },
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

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease")
            .field("model_id", &self.model_id)
            .field("engine_id", &self.engine_id)
            .field("base_url", &self.base_url)
            .finish()
    }
}

struct RuntimeState {
    running: Option<RunningInstance>,
    last_logs: Option<(String, Arc<LogBuffer>)>,
}

/// 一个等待 GPU 的请求。
#[derive(Debug, Clone)]
struct Waiter {
    id: u64,
    model_id: String,
    model_name: String,
    since: Instant,
    /// 取消信号：显式取消或客户端断开时触发。
    cancel: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

impl Inner {
    /// 当前等待队列快照。
    fn queue(&self) -> Vec<WaiterInfo> {
        let q = self.waiters.lock().unwrap();
        q.iter()
            .enumerate()
            .map(|(i, w)| WaiterInfo {
                id: w.id,
                model_id: w.model_id.clone(),
                model_name: w.model_name.clone(),
                waiting_secs: w.since.elapsed().as_secs(),
                position: i + 1,
                active: i == 0,
            })
            .collect()
    }

    /// 把等待者移出队列，并唤醒其他等待者重新检查队首。
    fn unregister_waiter(&self, id: u64) {
        {
            let mut q = self.waiters.lock().unwrap();
            if let Some(pos) = q.iter().position(|w| w.id == id) {
                q.remove(pos);
            }
        }
        // 队首可能变了，唤醒所有等待者重新检查。
        self.changed.notify_waiters();
        let waiters = self.queue();
        let _ = self.events.send(SchedulerEvent::Queue { waiters });
    }
}

struct Inner {
    catalog: RwLock<Catalog>,
    state: Arc<RwLock<RuntimeState>>,
    /// 正在启动中的模型 id（加载期间状态接口不阻塞）。
    loading: std::sync::Mutex<Option<String>>,
    config_dir: PathBuf,
    /// 等待 GPU 的请求队列，FIFO，保证先到先得。
    waiters: std::sync::Mutex<VecDeque<Waiter>>,
    next_waiter_id: AtomicU64,
    /// 调度状态变化广播。
    events: broadcast::Sender<SchedulerEvent>,
    /// 状态变化信号：唤醒正在等待的请求。
    changed: Notify,
    /// 跨进程 GPU 锁：防止同一台机器上多个 Verge 实例同时占用显存。
    gpu: std::sync::Mutex<crate::gpulock::GpuLock>,
}

/// 等待者登记的守卫：无论正常返回、显式取消还是客户端断开，都会把等待者从队列里摘掉。
struct WaiterGuard {
    inner: Arc<Inner>,
    waiter: Waiter,
    done: bool,
}

impl WaiterGuard {
    fn new(inner: Arc<Inner>, waiter: Waiter) -> Self {
        Self {
            inner,
            waiter,
            done: false,
        }
    }

    /// 正常结束：注销等待者并唤醒其他等待者。
    fn finish(mut self) {
        self.done = true;
        self.inner.unregister_waiter(self.waiter.id);
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.done {
            self.inner.unregister_waiter(self.waiter.id);
        }
    }
}

/// 单卡（独占 GPU）模型调度器：
/// - 同一时刻只运行一个引擎进程；
/// - 同一模型的并发请求共享读锁，可并行转发；
/// - 请求其他模型时按 FIFO 排队，先到先得，避免后来的请求插队；
/// - 等待中的请求可随时取消，客户端断开也会自动清理；
/// - 空闲超过 idle_timeout 自动释放 GPU。
pub struct Scheduler {
    inner: Arc<Inner>,
}

impl Clone for Scheduler {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl Scheduler {
    pub async fn new(config_dir: PathBuf) -> anyhow::Result<Self> {
        let catalog = load_catalog(&config_dir)?;
        let (events, _) = broadcast::channel(128);
        let gpu = crate::gpulock::GpuLock::new(&config_dir);
        let inner = Arc::new(Inner {
            catalog: RwLock::new(catalog),
            state: Arc::new(RwLock::new(RuntimeState {
                running: None,
                last_logs: None,
            })),
            loading: std::sync::Mutex::new(None),
            config_dir,
            waiters: std::sync::Mutex::new(VecDeque::new()),
            next_waiter_id: AtomicU64::new(1),
            events,
            changed: Notify::new(),
            gpu: std::sync::Mutex::new(gpu),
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

    /// 订阅调度状态变化。
    pub fn subscribe(&self) -> broadcast::Receiver<SchedulerEvent> {
        self.inner.events.subscribe()
    }

    /// 抢占跨进程 GPU 锁。别的实例正在用 GPU 时返回 GpuBusy。
    fn lock_gpu(&self) -> Result<(), SchedulerError> {
        let mut gpu = self.inner.gpu.lock().map_err(|_| {
            SchedulerError::Internal("GPU 锁状态异常".to_string())
        })?;
        gpu.try_acquire()
            .map_err(SchedulerError::GpuBusy)
    }

    /// 释放 GPU 锁（没有引擎在跑时调用）。
    fn unlock_gpu(&self) {
        if let Ok(mut gpu) = self.inner.gpu.lock() {
            gpu.release();
        }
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
                // 心跳：告诉别的实例「GPU 锁还热着」，避免它们把锁当成残留接管
                if let Ok(mut gpu) = inner.gpu.lock() {
                    gpu.heartbeat();
                }
                reap_once(&inner).await;
            }
        });
    }

    // ---------- 等待队列 ----------

    fn register_waiter(&self, model_id: &str, model_name: &str) -> Waiter {
        let id = self.inner.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        let waiter = Waiter {
            id,
            model_id: model_id.to_string(),
            model_name: model_name.to_string(),
            since: Instant::now(),
            cancel: Arc::new(Notify::new()),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        self.inner.waiters.lock().unwrap().push_back(waiter.clone());
        self.publish_queue();
        waiter
    }

    /// 是否队首：只有队首有资格发起模型切换，保证先到先得。
    fn is_head(&self, id: u64) -> bool {
        self.inner
            .waiters
            .lock()
            .unwrap()
            .front()
            .map(|w| w.id == id)
            .unwrap_or(false)
    }

    /// 当前等待队列快照。
    pub fn queue(&self) -> Vec<WaiterInfo> {
        self.inner.queue()
    }

    /// 取消一个等待中的请求。返回是否命中。
    pub fn cancel_waiter(&self, id: u64) -> bool {
        let target = {
            let q = self.inner.waiters.lock().unwrap();
            q.iter()
                .find(|w| w.id == id)
                .map(|w| (w.cancelled.clone(), w.cancel.clone()))
        };
        match target {
            Some((cancelled, cancel)) => {
                cancelled.store(true, Ordering::SeqCst);
                // notify_one 会存下一个许可，等待者随后一定能立刻收到信号。
                cancel.notify_one();
                // 立即出队，控制台里的这一行马上消失，不用等请求真正结束。
                self.inner.unregister_waiter(id);
                true
            }
            None => false,
        }
    }

    fn publish_queue(&self) {
        let waiters = self.queue();
        let _ = self
            .inner
            .events
            .send(SchedulerEvent::Queue { waiters });
    }

    async fn publish_running(&self) {
        let running = self.running_info().await;
        let loading = self.loading();
        let _ = self
            .inner
            .events
            .send(SchedulerEvent::Running { running, loading });
    }

    // ---------- 租约 ----------

    /// 尝试直接拿到租约：当前引擎正是所需模型时无需排队。
    async fn try_lease(
        &self,
        model: &ModelSpec,
        engine: &EngineSpec,
        key: &str,
    ) -> Option<Lease> {
        // 用 try_read 而非阻塞读：一旦有切换在排队，读锁也会被挡下，
        // 此时请求转入可见的等待队列，而不是静默阻塞。
        let guard = self.inner.state.clone().try_read_owned().ok()?;
        let inst = guard.running.as_ref()?;
        if inst.key != key {
            return None;
        }
        inst.touch();
        let base_url = inst.base_url.clone();
        Some(Lease {
            _guard: guard,
            model_id: model.id.clone(),
            key: key.to_string(),
            engine_id: engine.id.clone(),
            base_url,
            engine_model: model.engine_model.clone(),
        })
    }

    /// 获取某个模型的 GPU 租约：必要时停止旧引擎并启动新引擎。
    ///
    /// `wait_override` 可覆盖全局的等待超时（秒），供客户端自定义。
    pub async fn acquire(
        &self,
        model_ref: &str,
        wait_override: Option<Duration>,
    ) -> Result<Lease, SchedulerError> {
        let catalog = self.inner.catalog.read().await.clone();
        let (model, engine) = self.resolve(&catalog, model_ref)?;
        let key = Catalog::instance_key(&model, &engine);
        let acquire_timeout = wait_override
            .unwrap_or_else(|| Duration::from_secs(catalog.settings.acquire_timeout_secs.max(1)));
        let deadline = tokio::time::Instant::now() + acquire_timeout;

        // 快路径：当前引擎正是所需模型，直接共享读锁
        if let Some(lease) = self.try_lease(&model, &engine, &key).await {
            return Ok(lease);
        }

        // 登记等待者，进入 FIFO 队列
        let waiter = self.register_waiter(&model.id, &model.name);
        let guard = WaiterGuard::new(self.inner.clone(), waiter.clone());

        loop {
            if waiter.cancelled.load(Ordering::SeqCst) {
                return Err(SchedulerError::Cancelled(format!(
                    "请求已取消：{}",
                    model.name
                )));
            }

            // 复查快路径：可能已有别的请求把模型加载好了
            if let Some(lease) = self.try_lease(&model, &engine, &key).await {
                guard.finish();
                return Ok(lease);
            }

            // 非队首：等待被唤醒（队首变化或运行模型变化）
            if !self.is_head(waiter.id) {
                let changed = self.inner.changed.notified();
                tokio::pin!(changed);
                // 先登记再检查，避免错过唤醒
                changed.as_mut().enable();
                if self.is_head(waiter.id) {
                    continue;
                }
                tokio::select! {
                    _ = &mut changed => {}
                    _ = waiter.cancel.notified() => {}
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err(SchedulerError::Busy(
                            "等待 GPU 空闲超时，当前有其他模型正在处理请求".to_string(),
                        ));
                    }
                }
                continue;
            }

            // 队首：拿写锁执行切换
            let write_guard = tokio::select! {
                _ = waiter.cancel.notified() => {
                    return Err(SchedulerError::Cancelled(format!(
                        "请求已取消：{}",
                        model.name
                    )));
                }
                res = tokio::time::timeout_at(deadline, self.inner.state.clone().write_owned()) => res,
            };
            let mut w = match write_guard {
                Ok(w) => w,
                Err(_) => {
                    return Err(SchedulerError::Busy(
                        "等待 GPU 空闲超时，当前有其他模型正在处理请求".to_string(),
                    ))
                }
            };

            // 拿到写锁后再复查一次，避免不必要的切换
            if waiter.cancelled.load(Ordering::SeqCst) {
                return Err(SchedulerError::Cancelled(format!(
                    "请求已取消：{}",
                    model.name
                )));
            }
            if let Some(inst) = w.running.as_ref().filter(|i| i.key == key) {
                inst.touch();
                let base_url = inst.base_url.clone();
                let read_guard = w.downgrade();
                guard.finish();
                self.publish_running().await;
                return Ok(Lease {
                    _guard: read_guard,
                    model_id: model.id.clone(),
                    key,
                    engine_id: engine.id.clone(),
                    base_url,
                    engine_model: model.engine_model.clone(),
                });
            }

            precheck(&catalog, &model, &engine).map_err(map_start_err)?;
            // 抢占跨进程 GPU 锁：别的 Verge 实例正在用 GPU 时直接拒绝，不跟它抢显存。
            self.lock_gpu()?;
            if let Some(old) = w.running.take() {
                tracing::info!(target: "scheduler", "切换模型：停止 {}，释放 GPU", old.model_id);
                let logs = old.logs.clone();
                let old_model = old.model_id.clone();
                old.stop().await;
                w.last_logs = Some((old_model, logs));
            }

            self.set_loading(Some(&model.id));
            self.publish_running().await;
            // 启动引擎期间也可以取消：丢弃 start_instance 的 future 会连带结束子进程（kill_on_drop），
            // GPU 随即释放，队列里的下一位可以接手。
            let started = tokio::select! {
                res = start_instance(&catalog, &model, &engine) => res,
                _ = waiter.cancel.notified() => {
                    self.set_loading(None);
                    // 启动被取消，没有引擎在跑，把 GPU 锁还回去
                    self.unlock_gpu();
                    return Err(SchedulerError::Cancelled(format!(
                        "请求已取消：{}",
                        model.name
                    )));
                }
            };
            self.set_loading(None);
            let inst = match started {
                Ok(inst) => inst,
                Err(err) => {
                    self.unlock_gpu();
                    return Err(map_start_err(err));
                }
            };
            let base_url = inst.base_url.clone();
            tracing::info!(target: "scheduler", "模型 {} 已就绪：{}", model.id, base_url);
            w.running = Some(inst);
            // 切换期间可能收到了取消：引擎已经换好，但不再服务这个请求。
            if waiter.cancelled.load(Ordering::SeqCst) {
                return Err(SchedulerError::Cancelled(format!(
                    "请求已取消：{}",
                    model.name
                )));
            }
            let read_guard = w.downgrade();
            guard.finish();
            self.publish_running().await;
            return Ok(Lease {
                _guard: read_guard,
                model_id: model.id.clone(),
                key,
                engine_id: engine.id.clone(),
                base_url,
                engine_model: model.engine_model.clone(),
            });
        }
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
        // 手动加载同样要占 GPU，别的实例在用就直接拒绝
        self.lock_gpu()?;
        self.set_loading(Some(&model.id));
        let started = start_instance(&catalog, &model, &engine).await;
        self.set_loading(None);
        let inst = match started {
            Ok(inst) => inst,
            Err(err) => {
                self.unlock_gpu();
                return Err(map_start_err(err));
            }
        };
        let info = running_info_from(&inst, &catalog);
        tracing::info!(target: "scheduler", "模型 {} 已就绪：{}", model.id, inst.base_url);
        w.running = Some(inst);
        drop(w);
        self.publish_running().await;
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
            drop(w);
            self.unlock_gpu();
            self.publish_running().await;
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
            drop(w);
            // 没有引擎在跑了，把 GPU 锁还回去
            self.unlock_gpu();
            self.publish_running().await;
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
        self.unlock_gpu();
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
            // GPU 空出来了，把跨进程锁还回去
            if let Ok(mut gpu) = inner.gpu.lock() {
                gpu.release();
            }
        }
    }
}
