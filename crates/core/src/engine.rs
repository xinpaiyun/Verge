use crate::config::{expand_tilde, Catalog};
use crate::logbuf::LogBuffer;
use crate::types::{EngineSpec, ModelSpec};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 一个已启动的引擎进程。
pub struct RunningInstance {
    pub key: String,
    pub model_id: String,
    pub engine_id: String,
    pub port: u16,
    pub base_url: String,
    pub pid: u32,
    pub child: Child,
    pub logs: Arc<LogBuffer>,
    pub started_at: SystemTime,
    pub started_instant: Instant,
    pub last_used: AtomicU64,
}

impl RunningInstance {
    pub fn touch(&self) {
        self.last_used.store(now_secs(), Ordering::Relaxed);
    }

    pub fn last_used_secs_ago(&self) -> u64 {
        now_secs().saturating_sub(self.last_used.load(Ordering::Relaxed))
    }

    /// 优雅停止（先 SIGTERM / taskkill，超时后强杀整个进程组）。
    pub async fn stop(mut self) {
        let pid = self.pid;
        #[cfg(unix)]
        {
            let p = pid as i32;
            if p > 0 {
                unsafe {
                    libc::kill(-p, libc::SIGTERM);
                    libc::kill(p, libc::SIGTERM);
                }
            }
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T"])
                .output();
        }
        let graceful = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
        if graceful.is_err() {
            kill_tree(&mut self.child, pid).await;
        }
        tracing::info!(target: "engine", "已停止引擎 {}（模型 {}，pid {}）", self.engine_id, self.model_id, pid);
    }
}

struct RenderCtx {
    host: String,
    port: u16,
    model_id: String,
    model_name: String,
    model_path: String,
    model_dir: String,
    /// 引擎的托管安装目录（<配置目录>/managed/<引擎 id>）。
    install_dir: String,
    params: BTreeMap<String, String>,
}

fn render(template: &str, ctx: &RenderCtx) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('}') {
            let key = &after[..end];
            let replacement: Option<String> = match key {
                "host" => Some(ctx.host.clone()),
                "port" => Some(ctx.port.to_string()),
                "model_id" => Some(ctx.model_id.clone()),
                "model_name" => Some(ctx.model_name.clone()),
                "model_path" => Some(ctx.model_path.clone()),
                "model_dir" => Some(ctx.model_dir.clone()),
                "install_dir" => Some(ctx.install_dir.clone()),
                other => other
                    .strip_prefix("param.")
                    .map(|k| ctx.params.get(k).cloned().unwrap_or_default()),
            };
            match replacement {
                Some(v) => out.push_str(&v),
                None => {
                    out.push('{');
                    out.push_str(key);
                    out.push('}');
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push('{');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// 组装模板上下文（启动前检查与真正启动共用一份逻辑）。
fn build_ctx(
    catalog: &Catalog,
    model: &ModelSpec,
    engine: &EngineSpec,
    port: u16,
) -> Result<RenderCtx, String> {
    let model_path = if model.path.trim().is_empty() {
        String::new()
    } else {
        let p = expand_tilde(&model.path);
        if !p.exists() {
            return Err(format!("模型文件不存在：{}", p.display()));
        }
        p.display().to_string()
    };
    let model_dir = if model_path.is_empty() {
        String::new()
    } else {
        PathBuf::from(&model_path)
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    };
    let mut params = engine.default_params.clone();
    for (k, v) in &model.params {
        params.insert(k.clone(), v.clone());
    }
    Ok(RenderCtx {
        host: engine.host.clone(),
        port,
        model_id: model.id.clone(),
        model_name: model.name.clone(),
        model_path,
        model_dir,
        install_dir: crate::engineinstall::engine_dir(&catalog.install_root, &engine.id)
            .display()
            .to_string(),
        params,
    })
}

fn free_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// 构造启动命令。Windows 上 .cmd / .bat 不能直接 CreateProcess，
/// 得交给 cmd.exe 解释执行。
fn spawn_command(bin: &std::path::Path) -> Command {
    #[cfg(windows)]
    {
        let is_script = bin
            .extension()
            .map(|e| {
                let e = e.to_string_lossy().to_lowercase();
                e == "cmd" || e == "bat"
            })
            .unwrap_or(false);
        if is_script {
            let mut cmd = Command::new("cmd.exe");
            cmd.arg("/C").arg(bin);
            return cmd;
        }
    }
    Command::new(bin)
}

/// 启动前的轻量检查：显存预算、可执行文件、模型文件与工作目录。
/// 用于在停止当前引擎之前尽早失败，避免切换失败时误杀正在运行的模型。
pub fn precheck(catalog: &Catalog, model: &ModelSpec, engine: &EngineSpec) -> Result<(), String> {
    let settings = &catalog.settings;
    if model.vram_mb > 0 && settings.vram_budget_mb > 0 && model.vram_mb > settings.vram_budget_mb {
        return Err(format!(
            "显存预算不足：{} 预计需要 {} MB，当前预算 {} MB（可在 models.toml 的 [settings].vram_budget_mb 调整）",
            model.name, model.vram_mb, settings.vram_budget_mb
        ));
    }
    if catalog.resolve_command(engine).is_none() {
        return Err(format!(
            "未找到引擎 {} 的可执行文件 `{}`，请先安装或在引擎配置中修改 command",
            engine.name, engine.command
        ));
    }
    let ctx = build_ctx(catalog, model, engine, 0)?;
    if let Some(cwd) = engine.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(&render(cwd, &ctx));
        if !p.is_dir() {
            return Err(format!("引擎工作目录不存在：{}", p.display()));
        }
    }
    Ok(())
}

/// 启动一个模型对应的引擎进程，并等待就绪探针通过。
pub async fn start_instance(
    catalog: &Catalog,
    model: &ModelSpec,
    engine: &EngineSpec,
) -> Result<RunningInstance, String> {
    let settings = &catalog.settings;
    if model.vram_mb > 0 && settings.vram_budget_mb > 0 && model.vram_mb > settings.vram_budget_mb {
        return Err(format!(
            "显存预算不足：{} 预计需要 {} MB，当前预算 {} MB（可在 models.toml 的 [settings].vram_budget_mb 调整）",
            model.name, model.vram_mb, settings.vram_budget_mb
        ));
    }
    let bin = catalog.resolve_command(engine).ok_or_else(|| {
        format!(
            "未找到引擎 {} 的可执行文件 `{}`，请先安装或在引擎配置中修改 command",
            engine.name, engine.command
        )
    })?;

    let port = free_port().map_err(|e| format!("分配本地端口失败：{e}"))?;
    let ctx = build_ctx(catalog, model, engine, port)?;

    let args: Vec<String> = engine
        .args
        .iter()
        .chain(model.extra_args.iter())
        .map(|a| render(a, &ctx))
        .filter(|a| !a.is_empty())
        .collect();
    let mut envs = BTreeMap::new();
    for (k, v) in &engine.env {
        envs.insert(k.clone(), render(v, &ctx));
    }
    let cwd = match engine.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => {
            let p = expand_tilde(&render(c, &ctx));
            if !p.is_dir() {
                return Err(format!("引擎工作目录不存在：{}", p.display()));
            }
            Some(p)
        }
        None => None,
    };

    let logs = Arc::new(LogBuffer::new(800));
    logs.push(format!(
        "[verge] 启动 {}（{}）：{} {}",
        engine.name,
        model.id,
        bin.display(),
        args.join(" ")
    ));
    tracing::info!(target: "engine", "启动 {} -> {} {}", engine.id, bin.display(), args.join(" "));

    let mut cmd = spawn_command(&bin);
    cmd.args(&args)
        .envs(&envs)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    {
        // 独立进程组，停止时可连带清理子进程
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW，避免弹出控制台窗口
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd.spawn().map_err(|e| format!("启动引擎进程失败：{e}"))?;
    let pid = child.id().unwrap_or(0);

    if let Some(stdout) = child.stdout.take() {
        let logs = logs.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!(target: "engine", "{}", line);
                logs.push(line);
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let logs = logs.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!(target: "engine", "{}", line);
                logs.push(line);
            }
        });
    }

    let base_url = format!("http://{}:{}", engine.host, port);
    let ready_timeout = Duration::from_secs(engine.ready_timeout_secs.max(1));
    if let Err(err) = wait_ready(&mut child, engine, &base_url, port, ready_timeout).await {
        kill_tree(&mut child, pid).await;
        let tail: Vec<String> = logs.lines().into_iter().rev().take(10).collect();
        let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(format!("{err}\n--- 引擎日志 ---\n{tail}"));
    }

    Ok(RunningInstance {
        key: Catalog::instance_key(model, engine),
        model_id: model.id.clone(),
        engine_id: engine.id.clone(),
        port,
        base_url,
        pid,
        child,
        logs,
        started_at: SystemTime::now(),
        started_instant: Instant::now(),
        last_used: AtomicU64::new(now_secs()),
    })
}

async fn wait_ready(
    child: &mut Child,
    engine: &EngineSpec,
    base_url: &str,
    port: u16,
    timeout: Duration,
) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .map_err(|e| format!("创建健康检查客户端失败：{e}"))?;
    let deadline = Instant::now() + timeout;
    let health_path = engine.health_path.trim();
    let url = if health_path.is_empty() {
        String::new()
    } else if health_path.starts_with("http://") || health_path.starts_with("https://") {
        health_path.to_string()
    } else {
        format!(
            "{}/{}",
            base_url.trim_end_matches('/'),
            health_path.trim_start_matches('/')
        )
    };
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("引擎进程提前退出（{status}）"));
        }
        let ready = if url.is_empty() {
            tokio::net::TcpStream::connect((engine.host.as_str(), port)).await.is_ok()
        } else {
            match client.get(&url).send().await {
                Ok(resp) => resp.status().as_u16() < 500,
                Err(_) => false,
            }
        };
        if ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待引擎就绪超时（{} 秒）：{}",
                timeout.as_secs(),
                if url.is_empty() { base_url.to_string() } else { url }
            ));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn kill_tree(child: &mut Child, pid: u32) {
    #[cfg(unix)]
    {
        let p = pid as i32;
        if p > 0 {
            unsafe {
                libc::kill(-p, libc::SIGKILL);
                libc::kill(p, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output();
    }
    let _ = tokio::time::timeout(Duration::from_secs(3), child.kill()).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}
