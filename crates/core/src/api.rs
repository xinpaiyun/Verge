use crate::config::model_file_ready;
use crate::engineinstall::{read_installed, InstallManager, InstallState};
use crate::scheduler::{Lease, Scheduler, SchedulerError, SchedulerEvent};
use crate::types::{Capability, EngineSpec, ModelSpec};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::Stream;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::json;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, SystemTime};
use tokio::sync::broadcast::error::RecvError;
use tower_http::cors::{Any, CorsLayer};

pub struct AppState {
    pub scheduler: Arc<Scheduler>,
    pub config_dir: PathBuf,
    pub started_at: SystemTime,
    pub api_port: u16,
    pub client: reqwest::Client,
    /// 引擎一键安装管理器。
    pub installs: Arc<InstallManager>,
}

pub fn router(state: Arc<AppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(list_models))
        .route("/api/status", get(api_status))
        .route("/api/models", get(api_models))
        .route("/api/engines", get(api_engines))
        .route("/api/models/{id}/load", post(load_model))
        .route("/api/models/{id}/unload", post(unload_model))
        .route("/api/engines/{id}/stop", post(stop_engine))
        .route("/api/engines/{id}/install", post(install_engine))
        .route("/api/settings", post(api_settings))
        .route("/api/logs", get(api_logs))
        .route("/api/reload", post(reload_config))
        .route("/api/queue", get(api_queue))
        .route("/api/queue/{id}/cancel", post(cancel_queue_item))
        .route("/api/events", get(api_events))
        .route("/proxy/{engine_id}", any(raw_proxy_root))
        .route("/proxy/{engine_id}/{*path}", any(raw_proxy))
        .route("/v1/{*path}", any(unified_proxy))
        .layer(DefaultBodyLimit::max(512 * 1024 * 1024))
        .layer(cors)
        .with_state(state)
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "name": "verge",
        "version": env!("CARGO_PKG_VERSION")
    }))
}

async fn list_models(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let catalog = state.scheduler.catalog().await;
    let data: Vec<serde_json::Value> = catalog
        .models
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "object": "model",
                "created": 0,
                "owned_by": "verge",
                "name": m.name,
                "capability": m.capability,
                "engine": m.engine,
                "vram_mb": m.vram_mb,
                "available": model_file_ready(m),
                "enabled": m.enabled,
            })
        })
        .collect();
    Json(json!({ "object": "list", "data": data }))
}

async fn api_status(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let catalog = state.scheduler.catalog().await;
    let running = state.scheduler.running_info().await;
    let loading = state.scheduler.loading();
    let queue = state.scheduler.queue();
    let uptime = state.started_at.elapsed().map(|d| d.as_secs()).unwrap_or(0);
    Json(json!({
        "name": "Verge",
        "name_zh": "临界",
        "version": env!("CARGO_PKG_VERSION"),
        "api_base": format!("http://127.0.0.1:{}", state.api_port),
        "uptime_secs": uptime,
        "running": running,
        "loading": loading,
        "queue": queue,
        "queue_len": queue.len(),
        "vram_budget_mb": catalog.settings.vram_budget_mb,
        "idle_timeout_secs": catalog.settings.idle_timeout_secs,
        "acquire_timeout_secs": catalog.settings.acquire_timeout_secs,
        "model_count": catalog.models.len(),
        "engine_count": catalog.engines.len(),
        "config_dir": state.config_dir.display().to_string(),
    }))
}

/// 等待 GPU 的请求队列。
async fn api_queue(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let queue = state.scheduler.queue();
    Json(json!({ "queue": queue, "queue_len": queue.len() }))
}

/// 取消一个等待中的请求。
async fn cancel_queue_item(
    State(state): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> Response {
    if state.scheduler.cancel_waiter(id) {
        Json(json!({ "ok": true, "cancelled": id })).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": format!("等待请求 {id} 不存在或已结束"), "code": "waiter_not_found" })),
        )
            .into_response()
    }
}

/// 调度状态事件流（SSE）：运行中模型变化、加载状态、等待队列变化、引擎安装进度。
async fn api_events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.scheduler.subscribe();
    let irx = state.installs.subscribe();
    let first = Event::default().event("status").data(
        json!({
            "kind": "status",
            "running": state.scheduler.running_info().await,
            "loading": state.scheduler.loading(),
            "queue": state.scheduler.queue(),
        })
        .to_string(),
    );
    let stream = futures_util::stream::iter(vec![Ok(first)]).chain(futures_util::stream::unfold(
        (Some(rx), Some(irx)),
        |(mut rx, mut irx)| async move {
            loop {
                tokio::select! {
                    ev = recv_sched(&mut rx) => {
                        match ev {
                            Some(Ok(ev)) => {
                                let kind = match &ev {
                                    SchedulerEvent::Running { .. } => "running",
                                    SchedulerEvent::Queue { .. } => "queue",
                                };
                                let data = serde_json::to_string(&ev).unwrap_or_default();
                                let event = Event::default().event(kind).data(data);
                                return Some((Ok(event), (rx, irx)));
                            }
                            // 消费过慢导致丢事件：继续等下一条，状态查询接口始终可拿到全量。
                            Some(Err(RecvError::Lagged(_))) => continue,
                            Some(Err(RecvError::Closed)) => rx = None,
                            None => {}
                        }
                        if rx.is_none() && irx.is_none() {
                            return None;
                        }
                    }
                    iev = recv_install(&mut irx) => {
                        match iev {
                            Some(Ok(ev)) => {
                                let data = serde_json::to_string(&ev).unwrap_or_default();
                                let event = Event::default().event("install").data(data);
                                return Some((Ok(event), (rx, irx)));
                            }
                            Some(Err(RecvError::Lagged(_))) => continue,
                            Some(Err(RecvError::Closed)) => irx = None,
                            None => {}
                        }
                        if rx.is_none() && irx.is_none() {
                            return None;
                        }
                    }
                }
            }
        },
    ));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// 等待下一条调度事件；通道关闭后返回 None。
async fn recv_sched(
    rx: &mut Option<tokio::sync::broadcast::Receiver<SchedulerEvent>>,
) -> Option<Result<SchedulerEvent, RecvError>> {
    match rx {
        Some(r) => Some(r.recv().await),
        None => std::future::pending().await,
    }
}

/// 等待下一条安装事件；通道关闭后返回 None。
async fn recv_install(
    rx: &mut Option<tokio::sync::broadcast::Receiver<crate::engineinstall::InstallEvent>>,
) -> Option<Result<crate::engineinstall::InstallEvent, RecvError>> {
    match rx {
        Some(r) => Some(r.recv().await),
        None => std::future::pending().await,
    }
}

#[derive(Serialize)]
struct ModelView<'a> {
    #[serde(flatten)]
    spec: &'a ModelSpec,
    engine_name: String,
    engine_available: bool,
    file_ready: bool,
    running: bool,
    loading: bool,
}

async fn api_models(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let catalog = state.scheduler.catalog().await;
    let running = state.scheduler.running_info().await;
    let loading = state.scheduler.loading();
    let models: Vec<ModelView> = catalog
        .models
        .iter()
        .map(|m| {
            let engine = catalog.engine(&m.engine);
            let key = engine
                .map(|e| crate::config::Catalog::instance_key(m, e))
                .unwrap_or_else(|| format!("model:{}", m.id));
            ModelView {
                spec: m,
                engine_name: engine.map(|e| e.name.clone()).unwrap_or_else(|| m.engine.clone()),
                engine_available: engine.map(|e| catalog.engine_available(e)).unwrap_or(false),
                file_ready: model_file_ready(m),
                running: running.as_ref().map(|r| r.key == key).unwrap_or(false),
                loading: loading.as_deref() == Some(m.id.as_str()),
            }
        })
        .collect();
    Json(json!({ "models": models }))
}

#[derive(Serialize)]
struct EngineView<'a> {
    #[serde(flatten)]
    spec: &'a EngineSpec,
    available: bool,
    resolved_command: Option<String>,
    running: bool,
    install: Option<InstallView>,
}

/// 引擎的安装信息（是否支持一键安装、装了什么版本、进度如何）。
#[derive(Serialize)]
struct InstallView {
    /// 该引擎是否配置了安装来源。
    supported: bool,
    /// 是否已经装过。
    installed: bool,
    /// 已安装的版本。
    installed_version: Option<String>,
    /// 安装时间。
    installed_at: Option<String>,
    /// 安装目录。
    path: Option<String>,
    /// 目标版本（TOML 里配置的版本）。
    target_version: Option<String>,
    /// 下载地址。
    source: Option<String>,
    /// 归档大小（字节）。
    size: Option<u64>,
    /// 这个引擎在磁盘上实际占用的字节数。
    disk_bytes: u64,
    /// 安装说明。
    notes: Option<String>,
    /// 当前阶段：idle / downloading / verifying / extracting / done / failed。
    phase: String,
    /// 已下载字节。
    downloaded: u64,
    /// 归档总大小。
    total: u64,
    /// 失败原因。
    error: Option<String>,
    /// 是否正在安装。
    running: bool,
}

fn build_install_view(
    state: &AppState,
    catalog: &crate::config::Catalog,
    engine: &EngineSpec,
) -> Option<InstallView> {
    let spec = engine.install.as_ref()?;
    let installed = read_installed(&catalog.install_root, engine);
    let st: InstallState = state.installs.state(&engine.id);
    let resolved = spec.resolve();
    Some(InstallView {
        supported: resolved.is_some(),
        installed: installed.is_some(),
        installed_version: installed.as_ref().map(|i| i.version.clone()),
        installed_at: installed.as_ref().map(|i| i.installed_at.clone()),
        path: installed.as_ref().map(|_| {
            crate::engineinstall::engine_dir(&catalog.install_root, &engine.id)
                .display()
                .to_string()
        }),
        disk_bytes: crate::engineinstall::dir_size(&crate::engineinstall::engine_dir(
            &catalog.install_root,
            &engine.id,
        )),
        target_version: resolved.as_ref().map(|r| r.version.clone()),
        source: resolved.as_ref().map(|r| r.url.clone()),
        size: resolved.as_ref().and_then(|r| r.size),
        notes: spec.notes.clone(),
        phase: st.phase().to_string(),
        downloaded: st.downloaded(),
        total: st.total(),
        error: st.error().map(|s| s.to_string()),
        running: state.installs.is_running(&engine.id),
    })
}

async fn api_engines(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let catalog = state.scheduler.catalog().await;
    let running = state.scheduler.running_info().await;
    let engines: Vec<EngineView> = catalog
        .engines
        .iter()
        .map(|e| EngineView {
            spec: e,
            available: catalog.engine_available(e),
            resolved_command: catalog.resolve_command(e).map(|p| p.display().to_string()),
            running: running.as_ref().map(|r| r.engine_id == e.id).unwrap_or(false),
            install: build_install_view(&state, &catalog, e),
        })
        .collect();
    let install_root = catalog.install_root.display().to_string();
    let install_dir = catalog
        .settings
        .install_dir
        .clone()
        .unwrap_or_default();
    let total_disk_bytes = crate::engineinstall::dir_size(&catalog.install_root);
    Json(json!({
        "engines": engines,
        "install_root": install_root,
        "install_dir": install_dir,
        "total_disk_bytes": total_disk_bytes,
    }))
}

/// 修改全局设置（目前只有引擎安装目录）。
#[derive(serde::Deserialize, Default)]
struct SettingsRequest {
    /// 引擎安装目录；空字符串表示恢复默认（<配置目录>/managed）。
    #[serde(default)]
    install_dir: Option<String>,
}

async fn api_settings(
    State(state): State<Arc<AppState>>,
    body: Option<Json<SettingsRequest>>,
) -> Response {
    let Some(body) = body else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "缺少设置内容", "code": "bad_request" })),
        )
            .into_response();
    };
    let Some(raw) = body.0.install_dir.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "缺少 install_dir", "code": "bad_request" })),
        )
            .into_response();
    };
    let value = raw.trim();
    let models_path = state.config_dir.join("models.toml");
    // 填空等于「用默认目录」，把键删掉比留个空串干净。
    let write_result = if value.is_empty() {
        crate::config::remove_settings_field(&models_path, "install_dir")
    } else {
        crate::config::update_settings_field(&models_path, "install_dir", value)
    };
    if let Err(err) = write_result {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("{err:#}"), "code": "settings_write_failed" })),
        )
            .into_response();
    }
    // 目录建不出来就直接报错，别等到安装时才失败。
    let catalog = match state.scheduler.reload().await {
        Ok(()) => state.scheduler.catalog().await,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": format!("{err:#}"), "code": "reload_failed" })),
            )
                .into_response()
        }
    };
    if let Err(err) = std::fs::create_dir_all(&catalog.install_root) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": format!("无法创建安装目录 {}：{err}", catalog.install_root.display()),
                "code": "install_dir_unusable"
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "install_root": catalog.install_root.display().to_string(),
    }))
    .into_response()
}

/// 一键安装引擎的请求体。
#[derive(serde::Deserialize, Default)]
struct InstallRequest {
    /// 版本相同时也强制重新下载。
    #[serde(default)]
    force: bool,
}

async fn install_engine(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<InstallRequest>>,
) -> Response {
    let catalog = state.scheduler.catalog().await;
    let Some(engine) = catalog.engine(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": format!("引擎 {id} 不存在"), "code": "engine_not_found" })),
        )
            .into_response();
    };
    if engine.install.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": format!("引擎 {} 没有配置安装来源，请手动安装", engine.name),
                "code": "install_unsupported"
            })),
        )
            .into_response();
    }
    if engine.install.as_ref().and_then(|s| s.resolve()).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": format!(
                    "当前平台（{}）暂不支持一键安装 {}，请手动安装",
                    crate::types::platform_key(),
                    engine.name
                ),
                "code": "install_unsupported"
            })),
        )
            .into_response();
    }
    if state.installs.is_running(&id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "ok": false, "error": "该引擎正在安装中", "code": "install_running" })),
        )
            .into_response();
    }
    let force = body.map(|b| b.0.force).unwrap_or(false);
    let installs = state.installs.clone();
    let scheduler = state.scheduler.clone();
    let install_root = catalog.install_root.clone();
    let engine_id = engine.id.clone();
    let engine_name = engine.name.clone();
    // 下载可能很大，放后台跑，前端靠 SSE / 轮询看进度。
    tokio::spawn(async move {
        match installs.install(engine, force, &install_root).await {
            Ok(info) => {
                tracing::info!(target: "engine", "引擎 {engine_name} 安装完成：{}", info.version);
                // 装完重新读一次目录，让引擎立刻变成「已安装 / 可用」。
                let _ = scheduler.reload().await;
            }
            Err(err) => tracing::warn!(target: "engine", "引擎 {engine_name} 安装失败：{err}"),
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "engine_id": engine_id, "started": true })),
    )
        .into_response()
}

async fn load_model(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.scheduler.load(&id).await {
        Ok(info) => Json(json!({ "ok": true, "running": info })).into_response(),
        Err(err) => admin_error(err),
    }
}

async fn unload_model(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.scheduler.unload_model(&id).await {
        Ok(stopped) => Json(json!({ "ok": true, "stopped": stopped })).into_response(),
        Err(err) => admin_error(err),
    }
}

async fn stop_engine(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let stopped = state.scheduler.stop_engine(&id).await;
    Json(json!({ "ok": true, "stopped": stopped })).into_response()
}

async fn api_logs(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let (model_id, lines) = state.scheduler.logs().await;
    Json(json!({ "model_id": model_id, "lines": lines }))
}

async fn reload_config(State(state): State<Arc<AppState>>) -> Response {
    match state.scheduler.reload().await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": format!("{err:#}"), "code": "reload_failed" })),
        )
            .into_response(),
    }
}

fn sched_status(err: &SchedulerError) -> (StatusCode, &'static str) {
    match err {
        SchedulerError::ModelNotFound(_) => (StatusCode::NOT_FOUND, "model_not_found"),
        SchedulerError::EngineNotFound(_) => (StatusCode::BAD_REQUEST, "engine_not_found"),
        SchedulerError::NotAvailable(_) => (StatusCode::BAD_REQUEST, "model_unavailable"),
        SchedulerError::BudgetExceeded(_) => (StatusCode::CONFLICT, "vram_budget_exceeded"),
        SchedulerError::StartFailed(_) => (StatusCode::BAD_GATEWAY, "engine_start_failed"),
        SchedulerError::Busy(_) => (StatusCode::SERVICE_UNAVAILABLE, "engine_busy"),
        SchedulerError::Cancelled(_) => (StatusCode::SERVICE_UNAVAILABLE, "request_cancelled"),
        SchedulerError::GpuBusy(_) => (StatusCode::SERVICE_UNAVAILABLE, "gpu_busy"),
        SchedulerError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

fn admin_error(err: SchedulerError) -> Response {
    let (status, code) = sched_status(&err);
    (
        status,
        Json(json!({ "ok": false, "error": err.to_string(), "code": code })),
    )
        .into_response()
}

fn openai_error(status: StatusCode, message: impl Into<String>, code: &str) -> Response {
    let body = json!({
        "error": {
            "message": message.into(),
            "type": "verge_error",
            "code": code,
        }
    });
    (status, Json(body)).into_response()
}

fn sched_error_openai(err: SchedulerError) -> Response {
    let (status, code) = sched_status(&err);
    openai_error(status, err.to_string(), code)
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 解析客户端自定义的等待 GPU 超时（秒），来自 `x-verge-wait` 请求头。
/// 不传则使用 models.toml 里的 `settings.acquire_timeout_secs`。
fn wait_override(headers: &HeaderMap) -> Option<Duration> {
    header_str(headers, "x-verge-wait")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = &input[i + 1..i + 3];
                match u8::from_str_radix(hex, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            let decoded = percent_decode(v);
            if !decoded.trim().is_empty() {
                return Some(decoded.trim().to_string());
            }
        }
    }
    None
}

fn strip_query_param(query: &str, key: &str) -> String {
    query
        .split('&')
        .filter(|pair| {
            let k = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
            k != key
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn capability_for_path(path: &str) -> Option<Capability> {
    if path.contains("embedding") {
        Some(Capability::Embedding)
    } else if path.contains("rerank") {
        Some(Capability::Rerank)
    } else if path.starts_with("audio") {
        Some(Capability::Audio)
    } else if path.starts_with("images") || path.starts_with("image") {
        Some(Capability::Image)
    } else if path.starts_with("video") {
        Some(Capability::Video)
    } else if path.contains("ocr") {
        Some(Capability::Ocr)
    } else if path.contains("spatial") || path.contains("3d") {
        Some(Capability::Spatial)
    } else if path.contains("chat") || path.contains("completion") {
        Some(Capability::Text)
    } else {
        None
    }
}

pin_project_lite::pin_project! {
    struct GuardedStream<S> {
        #[pin]
        inner: S,
        // 只要响应体还在流式传输，就一直持有 GPU 租约
        _lease: Lease,
    }
}

impl<S: Stream> Stream for GuardedStream<S> {
    type Item = S::Item;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.project().inner.poll_next(cx)
    }
}

async fn forward(
    state: &Arc<AppState>,
    lease: Lease,
    method: Method,
    path_and_query: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let url = format!("{}{}", lease.base_url.trim_end_matches('/'), path_and_query);
    let mut filtered = HeaderMap::new();
    for (k, v) in headers.iter() {
        let name = k.as_str().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "host"
                | "content-length"
                | "connection"
                | "accept-encoding"
                | "transfer-encoding"
                | "keep-alive"
                | "upgrade"
                | "proxy-connection"
                | "te"
        ) {
            continue;
        }
        filtered.insert(k.clone(), v.clone());
    }
    let mut req = state.client.request(method, &url).headers(filtered);
    if !body.is_empty() {
        req = req.body(body);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let status = if e.is_timeout() {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return openai_error(status, format!("引擎请求失败：{e}"), "engine_unreachable");
        }
    };
    let status = resp.status();
    let mut out_headers = HeaderMap::new();
    for (k, v) in resp.headers().iter() {
        let name = k.as_str().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "content-length"
                | "content-encoding"
                | "upgrade"
                | "trailer"
        ) {
            continue;
        }
        out_headers.insert(k.clone(), v.clone());
    }
    let stream = GuardedStream {
        inner: resp.bytes_stream(),
        _lease: lease,
    };
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    *response.headers_mut() = out_headers;
    response
}

/// OpenAI 兼容的统一入口：/v1/chat/completions、/v1/embeddings、/v1/audio/... 等全部经此转发。
async fn unified_proxy(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    let path_rest = path.trim_start_matches("/v1/").to_string();
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let looks_json = content_type.contains("application/json")
        || body.first().map(|b| *b == b'{').unwrap_or(false);

    let mut json_body: Option<serde_json::Value> = None;
    let mut requested_model: Option<String> = None;
    if looks_json && !body.is_empty() {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
            requested_model = v
                .get("model")
                .and_then(|m| m.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            json_body = Some(v);
        }
    }
    if requested_model.is_none() {
        requested_model = header_str(&headers, "x-verge-model")
            .or_else(|| query_param(uri.query(), "model"));
    }

    let catalog = state.scheduler.catalog().await;
    let model_id = match requested_model {
        Some(m) => m,
        None => {
            let cap = capability_for_path(&path_rest);
            let running = state.scheduler.running_info().await;
            let candidate = running
                .as_ref()
                .and_then(|r| {
                    let m = catalog.model(&r.model_id)?;
                    match cap {
                        Some(c) if m.capability != c => None,
                        _ => Some(m.id.clone()),
                    }
                })
                .or_else(|| {
                    catalog
                        .models
                        .iter()
                        .find(|m| {
                            m.enabled
                                && match cap {
                                    Some(c) => m.capability == c,
                                    None => true,
                                }
                        })
                        .map(|m| m.id.clone())
                });
            match candidate {
                Some(id) => id,
                None => {
                    return openai_error(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "请求未指定 model，且没有可用的{}模型",
                            cap.map(|c| c.label()).unwrap_or("")
                        ),
                        "model_required",
                    )
                }
            }
        }
    };

    let lease = match state.scheduler.acquire(&model_id, wait_override(&headers)).await {
        Ok(l) => l,
        Err(e) => return sched_error_openai(e),
    };

    // 部分引擎（如 Xinference）需要把请求里的 model 改成引擎内部的模型名
    let out_body = if let Some(engine_model) = &lease.engine_model {
        if let Some(mut v) = json_body {
            if v.get("model").map(|x| x.is_string()).unwrap_or(false) {
                v["model"] = serde_json::Value::String(engine_model.clone());
            }
            Bytes::from(serde_json::to_vec(&v).unwrap_or_else(|_| body.to_vec()))
        } else {
            body
        }
    } else {
        body
    };

    let path_and_query = match uri.query() {
        Some(q) if !q.is_empty() => format!("{path}?{q}"),
        _ => path,
    };
    forward(&state, lease, method, path_and_query, headers, out_body).await
}

async fn raw_proxy_root(
    State(state): State<Arc<AppState>>,
    Path(engine_id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    raw_proxy_impl(state, engine_id, String::new(), method, uri, headers, body).await
}

async fn raw_proxy(
    State(state): State<Arc<AppState>>,
    Path((engine_id, path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    raw_proxy_impl(state, engine_id, path, method, uri, headers, body).await
}

/// 引擎原生 API 透传：/proxy/{engine_id}/{*path}?model=xxx
/// 适用于 ComfyUI（/prompt、/view、/ws）、Forge（/sdapi/v1/...）等非 OpenAI 协议引擎。
async fn raw_proxy_impl(
    state: Arc<AppState>,
    engine_id: String,
    path: String,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let catalog = state.scheduler.catalog().await;
    if catalog.engine(&engine_id).is_none() {
        return openai_error(
            StatusCode::NOT_FOUND,
            format!("引擎 {engine_id} 不存在"),
            "engine_not_found",
        );
    }
    let requested = query_param(uri.query(), "model")
        .or_else(|| header_str(&headers, "x-verge-model"));
    let model_id = match requested {
        Some(m) => m,
        None => {
            let running = state.scheduler.running_info().await;
            if let Some(r) = running.filter(|r| r.engine_id == engine_id) {
                r.model_id
            } else {
                match catalog
                    .models
                    .iter()
                    .find(|m| m.enabled && m.engine == engine_id)
                    .map(|m| m.id.clone())
                {
                    Some(id) => id,
                    None => {
                        return openai_error(
                            StatusCode::BAD_REQUEST,
                            format!("引擎 {engine_id} 下没有可用模型，请先添加模型或指定 model"),
                            "model_required",
                        )
                    }
                }
            }
        }
    };
    // 先确认模型归属的引擎，避免为错误请求切换 GPU
    match catalog.resolve(&model_id) {
        Some((_, engine)) if engine.id == engine_id => {}
        Some((_, engine)) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                format!("模型 {model_id} 属于引擎 {}，不是 {engine_id}", engine.id),
                "engine_mismatch",
            );
        }
        None => {
            return openai_error(
                StatusCode::NOT_FOUND,
                format!("模型不存在：{model_id}"),
                "model_not_found",
            );
        }
    }
    let lease = match state.scheduler.acquire(&model_id, wait_override(&headers)).await {
        Ok(l) => l,
        Err(e) => return sched_error_openai(e),
    };
    let path_part = format!("/{}", path.trim_start_matches('/'));
    let query = uri
        .query()
        .map(|q| strip_query_param(q, "model"))
        .filter(|q| !q.is_empty());
    let path_and_query = match query {
        Some(q) => format!("{path_part}?{q}"),
        None => path_part,
    };
    forward(&state, lease, method, path_and_query, headers, body).await
}
