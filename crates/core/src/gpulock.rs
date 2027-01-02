//! 跨进程 GPU 锁：同一台机器上只允许一个 Verge 实例占用 GPU。
//!
//! 做法：在配置目录下放一个 `gpu.lock` 文件，用「创建时必须不存在」的原子语义抢占。
//! 持锁期间由 reaper 定时刷新文件时间戳（心跳）；心跳超时的锁说明持锁进程已经不在了，
//! 可以被接管，避免进程异常退出后锁永远卡住。
//!
//! 锁文件内容是持锁进程的 PID，方便定位是谁占着。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 锁文件名（放在配置目录下）。
const LOCK_FILE: &str = "gpu.lock";

/// 心跳超过这个时长没有刷新，视为持锁进程已经不在了。
const STALE_AFTER: Duration = Duration::from_secs(15);

pub struct GpuLock {
    path: PathBuf,
    held: bool,
    stale_after: Duration,
}

impl GpuLock {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join(LOCK_FILE),
            held: false,
            stale_after: STALE_AFTER,
        }
    }

    /// 自定义心跳超时时间（测试用）。
    pub fn with_stale_after(config_dir: &Path, stale_after: Duration) -> Self {
        Self {
            path: config_dir.join(LOCK_FILE),
            held: false,
            stale_after,
        }
    }

    /// 抢占 GPU。成功返回 `Ok(())`，失败返回 Err，描述里带上占用者的 PID。
    pub fn try_acquire(&mut self) -> Result<(), String> {
        if self.held {
            return Ok(());
        }
        match self.create_lock() {
            Ok(()) => {
                self.held = true;
                Ok(())
            }
            Err(err) => {
                // 残留锁：心跳超时就可以接管
                if self.is_stale() {
                    let _ = fs::remove_file(&self.path);
                    match self.create_lock() {
                        Ok(()) => {
                            self.held = true;
                            Ok(())
                        }
                        Err(err) => Err(self.describe(&err)),
                    }
                } else {
                    Err(self.describe(&err))
                }
            }
        }
    }

    /// 刷新心跳（只有持锁时才有意义）。
    pub fn heartbeat(&mut self) {
        if self.held {
            let _ = self.write_pid();
        }
    }

    /// 释放锁。只有锁确实属于自己时才删文件。
    pub fn release(&mut self) {
        if !self.held {
            return;
        }
        self.held = false;
        let owner = self.read_pid();
        let mine = owner == Some(std::process::id());
        // 读不出来（文件被换过）时也按「不是自己的」处理，保守起见不删。
        if mine {
            let _ = fs::remove_file(&self.path);
        }
    }

    /// 当前是否持锁。
    pub fn is_held(&self) -> bool {
        self.held
    }

    fn create_lock(&self) -> std::io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&self.path)?;
        file.write_all(self.pid_bytes().as_bytes())?;
        Ok(())
    }

    fn write_pid(&self) -> std::io::Result<()> {
        fs::write(&self.path, self.pid_bytes())
    }

    fn pid_bytes(&self) -> String {
        format!("{}\n", std::process::id())
    }

    fn read_pid(&self) -> Option<u32> {
        let text = fs::read_to_string(&self.path).ok()?;
        text.trim().parse::<u32>().ok()
    }

    /// 锁文件的心跳是否已经过期。
    fn is_stale(&self) -> bool {
        let Ok(meta) = fs::metadata(&self.path) else {
            return true;
        };
        let Ok(modified) = meta.modified() else {
            return false;
        };
        SystemTime::now()
            .duration_since(modified)
            .map(|age| age > self.stale_after)
            .unwrap_or(false)
    }

    fn describe(&self, err: &std::io::Error) -> String {
        match self.read_pid() {
            Some(pid) => format!("另一个 Verge 实例（PID {pid}）正在占用 GPU"),
            None => format!("GPU 已被占用（{err}）"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("verge-gpulock-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 同一目录只能有一个实例持锁() {
        let dir = temp_dir("exclusive");
        let mut a = GpuLock::new(&dir);
        let mut b = GpuLock::new(&dir);
        assert!(a.try_acquire().is_ok());
        let err = b.try_acquire().unwrap_err();
        assert!(err.contains("正在占用 GPU"), "{err}");
        a.release();
        assert!(b.try_acquire().is_ok());
        b.release();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 心跳过期的残留锁可被接管() {
        let dir = temp_dir("stale");
        // 模拟持锁进程异常退出：文件还在，但心跳很久没刷新
        fs::write(dir.join(LOCK_FILE), "424242\n").unwrap();
        let mut b = GpuLock::with_stale_after(&dir, Duration::ZERO);
        assert!(b.try_acquire().is_ok());
        b.release();
        let _ = fs::remove_dir_all(&dir);
    }
}
