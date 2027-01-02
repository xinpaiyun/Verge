use crate::api::{self, AppState};
use crate::config::home_dir;
use crate::scheduler::Scheduler;
use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub fn default_config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("VERGE_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    home_dir().join(".verge").join("config")
}

/// 已绑定端口的 Verge API 服务。
pub struct Server {
    pub state: Arc<AppState>,
    pub local_addr: SocketAddr,
    listener: tokio::net::TcpListener,
}

impl Server {
    /// 绑定地址并加载配置。port 为 0 或端口被占用时自动选择空闲端口。
    pub async fn bind(config_dir: Option<PathBuf>, host: &str, port: u16) -> Result<Self> {
        let dir = config_dir.unwrap_or_else(default_config_dir);
        let scheduler = Arc::new(Scheduler::new(dir.clone()).await.context("初始化调度器失败")?);
        let bind_host = if host.trim().is_empty() { "127.0.0.1" } else { host };
        let listener = match tokio::net::TcpListener::bind((bind_host, port)).await {
            Ok(l) => l,
            Err(err) if port != 0 => {
                tracing::warn!("端口 {port} 不可用（{err}），改用随机空闲端口");
                tokio::net::TcpListener::bind((bind_host, 0u16))
                    .await
                    .context("绑定本地端口失败")?
            }
            Err(err) => return Err(err).context("绑定本地端口失败"),
        };
        let local_addr = listener.local_addr()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .context("初始化 HTTP 客户端失败")?;
        let installs = crate::engineinstall::InstallManager::new(dir.clone());
        let state = Arc::new(AppState {
            scheduler,
            config_dir: dir,
            started_at: SystemTime::now(),
            api_port: local_addr.port(),
            client,
            installs,
        });
        Ok(Self {
            state,
            local_addr,
            listener,
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_addr.port())
    }

    pub async fn run(self) -> Result<()> {
        let app = api::router(self.state.clone());
        axum::serve(self.listener, app).await.context("API 服务异常退出")?;
        Ok(())
    }
}
