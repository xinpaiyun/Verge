#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use verge_core::server::{default_config_dir, Server};
use std::sync::mpsc;
use tauri::State;

struct ApiBase(String);

#[tauri::command]
fn api_base(state: State<'_, ApiBase>) -> String {
    state.0.clone()
}

fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init();

    let (base_tx, base_rx) = mpsc::channel::<Result<String, String>>();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    // 内嵌的 Verge API 服务跑在独立线程的 tokio 运行时里
    let server_thread = std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = base_tx.send(Err(format!("创建运行时失败：{e}")));
                return;
            }
        };
        rt.block_on(async move {
            let dir = default_config_dir();
            // 端口优先级：models.toml 里显式配置的 > 实例默认值
            // （开发实例 11435，安装实例 11436）
            let instance = verge_core::instance::detect();
            let port = verge_core::instance::resolve_api_port(
                verge_core::config::load_catalog(&dir)
                    .ok()
                    .map(|c| c.settings.api_port),
                instance,
            );
            let server = match Server::bind(Some(dir), "127.0.0.1", port).await {
                Ok(s) => s,
                Err(e) => {
                    let _ = base_tx.send(Err(format!("{e:#}")));
                    return;
                }
            };
            let base = server.base_url();
            let scheduler = server.state.scheduler.clone();
            let _ = base_tx.send(Ok(base));
            tokio::select! {
                _ = server.run() => {}
                _ = shutdown_rx => {}
            }
            scheduler.shutdown().await;
        });
    });

    let base = match base_rx.recv() {
        Ok(Ok(base)) => base,
        Ok(Err(e)) => {
            eprintln!("Verge 服务启动失败：{e}");
            String::new()
        }
        Err(_) => String::new(),
    };

    let app = tauri::Builder::default()
        .manage(ApiBase(base))
        // 引擎安装目录用系统原生文件夹选择器来挑
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![api_base])
        .build(tauri::generate_context!())
        .expect("构建桌面应用失败");

    let mut shutdown_tx = Some(shutdown_tx);
    let mut server_thread = Some(server_thread);
    app.run(move |_handle, event| {
        if let tauri::RunEvent::Exit = event {
            if let Some(tx) = shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = server_thread.take() {
                let _ = handle.join();
            }
        }
    });
}
