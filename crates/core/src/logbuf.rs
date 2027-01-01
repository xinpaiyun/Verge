use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// 环形日志缓冲区，保存引擎进程最近的 stdout/stderr。
#[derive(Clone)]
pub struct LogBuffer {
    inner: Arc<Mutex<VecDeque<String>>>,
    cap: usize,
}

impl LogBuffer {
    pub fn new(cap: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(cap.min(256)))),
            cap: cap.max(16),
        }
    }

    pub fn push(&self, line: impl Into<String>) {
        if let Ok(mut buf) = self.inner.lock() {
            while buf.len() >= self.cap {
                buf.pop_front();
            }
            buf.push_back(line.into());
        }
    }

    pub fn lines(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|buf| buf.iter().cloned().collect())
            .unwrap_or_default()
    }
}
