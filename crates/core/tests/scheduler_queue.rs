//! 调度器回归测试：等待队列可见、FIFO 顺序、取消、以及跨进程 GPU 锁。
//!
//! 用仓库内的假引擎（`src/bin/fake_engine.rs`）当后端，配置写进临时目录，
//! 不依赖任何外部程序。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use verge_core::scheduler::{Lease, Scheduler, SchedulerError};

/// 写一套测试用的配置（一个假引擎 + 三个模型）。
fn write_fixture(dir: &Path, delay: f64) {
    std::fs::create_dir_all(dir.join("engines")).unwrap();
    // TOML 字符串里反斜杠要转义
    let exe = env!("CARGO_BIN_EXE_fake_engine").replace('\\', "\\\\");
    let engine = format!(
        r#"id = "fake"
name = "假引擎"
description = "测试用假引擎"
capabilities = ["text"]
protocol = "openai"
command = "{exe}"
args = ["--port", "{{port}}", "--name", "{{model_id}}", "--delay", "{delay}"]
health_path = "/health"
ready_timeout_secs = 30
idle_timeout_secs = 120
"#,
        delay = delay
    );
    std::fs::write(dir.join("engines").join("fake.toml"), engine).unwrap();

    let mut models = String::from(
        "[settings]\nvram_budget_mb = 8192\nidle_timeout_secs = 120\nacquire_timeout_secs = 30\napi_port = 11435\n",
    );
    for id in ["alpha", "beta", "gamma"] {
        models.push_str(&format!(
            "\n[[models]]\nid = \"{id}\"\nname = \"{id} 模型\"\nengine = \"fake\"\ncapability = \"text\"\nvram_mb = 1000\n"
        ));
    }
    std::fs::write(dir.join("models.toml"), models).unwrap();
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("verge-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 一直等到条件成立，超时就失败。
fn wait_until<F: Fn() -> bool>(f: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    f()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 等待队列可见且按到达顺序排队() {
    let dir = temp_dir("queue-order");
    write_fixture(&dir, 0.2);
    let scheduler = Scheduler::new(dir.clone()).await.unwrap();

    // 占住 GPU：alpha 正常加载并持有租约
    let lease: Lease = scheduler.acquire("alpha", None).await.unwrap();
    assert_eq!(lease.model_id, "alpha");

    // 后到的请求排队：先 beta，等它确实进了队列，再放 gamma
    let s1 = scheduler.clone();
    let beta = tokio::spawn(async move { s1.acquire("beta", None).await });
    assert!(
        wait_until(
            || scheduler.queue().iter().any(|w| w.model_id == "beta"),
            Duration::from_secs(10)
        ),
        "beta 应该进入等待队列，实际：{:?}",
        scheduler.queue()
    );
    let s2 = scheduler.clone();
    let gamma = tokio::spawn(async move { s2.acquire("gamma", None).await });

    assert!(
        wait_until(|| scheduler.queue().len() >= 2, Duration::from_secs(10)),
        "两个请求都应该进入等待队列，实际：{:?}",
        scheduler.queue()
    );

    let queue = scheduler.queue();
    assert_eq!(queue[0].model_id, "beta", "先到的请求应该排在前面");
    assert_eq!(queue[1].model_id, "gamma");
    assert!(queue[0].active, "队首应该有 active 标记");
    assert!(queue[0].waiting_secs < 5);

    // 放掉 alpha 的租约，两个排队请求依次切换成功
    drop(lease);
    let beta = beta.await.unwrap().unwrap();
    assert_eq!(beta.model_id, "beta");
    // 放掉 beta 的租约，gamma 才能拿写锁做切换
    drop(beta);
    let gamma = gamma.await.unwrap().unwrap();
    assert_eq!(gamma.model_id, "gamma");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 取消排队请求后立即出队并返回取消错误() {
    let dir = temp_dir("cancel");
    write_fixture(&dir, 0.2);
    let scheduler = Scheduler::new(dir.clone()).await.unwrap();

    let lease = scheduler.acquire("alpha", None).await.unwrap();

    let s1 = scheduler.clone();
    let beta = tokio::spawn(async move { s1.acquire("beta", None).await });

    assert!(
        wait_until(|| !scheduler.queue().is_empty(), Duration::from_secs(10)),
        "beta 应该进入等待队列"
    );
    let waiter = scheduler.queue()[0].clone();
    assert_eq!(waiter.model_id, "beta");

    assert!(scheduler.cancel_waiter(waiter.id), "取消应该命中");
    assert!(
        wait_until(|| scheduler.queue().is_empty(), Duration::from_secs(5)),
        "取消后队列应该立刻清空，实际：{:?}",
        scheduler.queue()
    );

    let result = beta.await.unwrap();
    match result {
        Err(SchedulerError::Cancelled(msg)) => assert!(msg.contains("beta"), "{msg}"),
        other => panic!("被取消的请求应该返回 Cancelled，实际：{other:?}"),
    }

    drop(lease);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 等待超时时返回忙碌错误() {
    let dir = temp_dir("timeout");
    write_fixture(&dir, 0.2);
    let scheduler = Scheduler::new(dir.clone()).await.unwrap();

    let lease = scheduler.acquire("alpha", None).await.unwrap();

    // 只给 1 秒等待时间，GPU 被占着，必然超时
    let result = scheduler.acquire("beta", Some(Duration::from_secs(1))).await;
    match result {
        Err(SchedulerError::Busy(msg)) => assert!(msg.contains("GPU"), "{msg}"),
        other => panic!("应该返回 Busy，实际：{other:?}"),
    }

    drop(lease);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 同一配置目录下第二个实例抢不到GPU() {
    let dir = temp_dir("gpu-lock");
    write_fixture(&dir, 0.2);
    // 两个实例共用一份配置目录
    let a = Scheduler::new(dir.clone()).await.unwrap();
    let b = Scheduler::new(dir.clone()).await.unwrap();

    let lease = a.acquire("alpha", None).await.unwrap();
    assert_eq!(lease.model_id, "alpha");

    // a 占着 GPU，b 不该跟它抢显存
    match b.acquire("beta", Some(Duration::from_secs(5))).await {
        Err(SchedulerError::GpuBusy(msg)) => assert!(msg.contains("占用 GPU"), "{msg}"),
        other => panic!("应该返回 GpuBusy，实际：{other:?}"),
    }

    // a 卸载模型后释放 GPU 锁，b 才能接手
    drop(lease);
    assert!(a.unload_model("alpha").await.unwrap());
    let lease_b = b.acquire("beta", Some(Duration::from_secs(20))).await.unwrap();
    assert_eq!(lease_b.model_id, "beta");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 客户端断开后等待者自动清理() {
    let dir = temp_dir("cleanup");
    write_fixture(&dir, 0.2);
    let scheduler = Scheduler::new(dir.clone()).await.unwrap();

    let lease = scheduler.acquire("alpha", None).await.unwrap();

    {
        let s1 = scheduler.clone();
        let beta = tokio::spawn(async move { s1.acquire("beta", None).await });
        assert!(
            wait_until(|| !scheduler.queue().is_empty(), Duration::from_secs(10)),
            "beta 应该进入等待队列"
        );
        beta.abort();
    }

    assert!(
        wait_until(|| scheduler.queue().is_empty(), Duration::from_secs(5)),
        "任务被取消后等待者应该自动出队，实际：{:?}",
        scheduler.queue()
    );

    drop(lease);
    let _ = std::fs::remove_dir_all(&dir);
}
