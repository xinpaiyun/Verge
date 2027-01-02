use verge_core::server::{default_config_dir, Server};
use std::path::PathBuf;

fn print_help() {
    println!(
        "verged {}\n\nVerge（临界）本地模型统一调度守护进程\n\n用法:\n  verged [选项]\n\n选项:\n  -c, --config <目录>   配置目录（默认 ~/.verge/config，可用 VERGE_CONFIG_DIR 覆盖）\n      --host <地址>     监听地址（默认 127.0.0.1）\n  -p, --port <端口>     监听端口（默认取 models.toml 的 settings.api_port，被占用时自动改用空闲端口）\n  -h, --help            显示帮助\n  -V, --version         显示版本\n\n环境变量:\n  VERGE_CONFIG_DIR      配置目录\n  RUST_LOG              日志级别（默认 info）",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut config_dir: Option<PathBuf> = None;
    let mut host = "127.0.0.1".to_string();
    let mut port: Option<u16> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                config_dir = args.get(i).map(PathBuf::from);
            }
            "--host" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    host = v.clone();
                }
            }
            "--port" | "-p" => {
                i += 1;
                port = args.get(i).and_then(|v| v.parse().ok());
            }
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--version" | "-V" => {
                println!("verged {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            other => {
                eprintln!("未知参数: {other}");
                print_help();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("创建 tokio 运行时失败");

    rt.block_on(async move {
        let dir = config_dir.unwrap_or_else(default_config_dir);
        // 端口优先级：命令行 --port > models.toml 里显式配置的 > 实例默认值
        // （开发实例 11435，安装实例 11436，避免和另一个实例撞端口）
        let instance = verge_core::instance::detect();
        let port = port.unwrap_or_else(|| {
            verge_core::instance::resolve_api_port(
                verge_core::config::load_catalog(&dir)
                    .ok()
                    .map(|c| c.settings.api_port),
                instance,
            )
        });
        let server = match Server::bind(Some(dir.clone()), &host, port).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("启动失败: {e:#}");
                std::process::exit(1);
            }
        };
        let base = server.base_url();
        let scheduler = server.state.scheduler.clone();
        tracing::info!("Verge API: {base}");
        tracing::info!("OpenAI 兼容入口: {base}/v1");
        tracing::info!("配置目录: {}", dir.display());

        tokio::select! {
            res = server.run() => {
                if let Err(e) = res {
                    tracing::error!("API 服务退出: {e:#}");
                }
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("收到退出信号，正在停止运行中的引擎…");
            }
        }
        scheduler.shutdown().await;
    });
}
