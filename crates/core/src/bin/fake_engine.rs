//! 测试用的假引擎：起一个最小 HTTP 服务，模拟 OpenAI 兼容接口。
//!
//! 用法：`fake_engine --port <端口> --name <模型名> --delay <就绪前等待秒数>`
//! `--delay` 用来模拟「模型加载需要时间」，就绪前不监听端口。

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

#[derive(Clone)]
struct EngineState {
    name: String,
}

async fn health() -> &'static str {
    "ok"
}

async fn models(State(st): State<EngineState>) -> Json<Value> {
    Json(json!({
        "object": "list",
        "data": [{ "id": st.name, "object": "model", "owned_by": "fake" }]
    }))
}

async fn chat(State(st): State<EngineState>, body: String) -> Json<Value> {
    let model = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| st.name.clone());
    Json(json!({
        "id": "chatcmpl-fake",
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "ok" },
            "finish_reason": "stop"
        }]
    }))
}

fn arg(name: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == name {
            return args.next();
        }
        if let Some(rest) = a.strip_prefix(&format!("{name}=")) {
            return Some(rest.to_string());
        }
    }
    None
}

#[tokio::main]
async fn main() {
    let port: u16 = arg("--port").and_then(|v| v.parse().ok()).unwrap_or(0);
    let name = arg("--name").unwrap_or_else(|| "fake".to_string());
    let delay: f64 = arg("--delay").and_then(|v| v.parse().ok()).unwrap_or(0.0);

    if delay > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
    }

    let state = EngineState { name: name.clone() };
    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .with_state(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("fake engine {name} failed to bind {addr}: {err}");
            std::process::exit(1);
        }
    };
    println!("fake engine {name} listening on {port}");
    let _ = axum::serve(listener, app).await;
}
