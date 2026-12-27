//! 统一的后台任务管理。消除扫描、清理、迁移三个模块重复的线程管理逻辑。
//! 通用任务管理器尚未接入现有后台线程，暂不参与当前版本构建。

#![allow(dead_code)]

use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Instant;

/// 后台异步任务的通用管理器。
///
/// 避免在 `Cleaner` 中重复处理 rx、running、started 等字段的逻辑。
pub struct BackgroundTask<T> {
    /// 结果接收端。
    rx: Option<Receiver<T>>,
    /// 是否正在运行。
    running: bool,
    /// 任务启动时间，用于强制最小加载动画时长。
    started: Option<Instant>,
}

impl<T> BackgroundTask<T> {
    /// 创建一个新的后台任务管理器。
    pub fn new() -> Self {
        BackgroundTask {
            rx: None,
            running: false,
            started: None,
        }
    }

    /// 启动一个后台任务。
    pub fn start(&mut self, receiver: Receiver<T>) {
        self.rx = Some(receiver);
        self.running = true;
        self.started = Some(Instant::now());
    }

    /// 检查任务是否正在运行。
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// 检查任务启动后经过的时间（毫秒）。
    pub fn elapsed_ms(&self) -> u128 {
        self.started
            .map(|t| t.elapsed().as_millis())
            .unwrap_or(0)
    }

    /// 轮询获取任务结果。若未完成或最小加载时间未满，返回 `None`。
    ///
    /// `min_ms` 参数指定最小加载时间（毫秒），确保加载动画至少显示该时长。
    pub fn poll(&mut self, min_ms: u128) -> Option<T> {
        let Some(receiver) = &self.rx else {
            return None;
        };

        // 检查是否已达到最小加载时间
        if self.elapsed_ms() < min_ms {
            return None;
        }

        match receiver.try_recv() {
            Ok(result) => {
                self.rx = None;
                self.running = false;
                self.started = None;
                Some(result)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                // 任务意外中断
                self.rx = None;
                self.running = false;
                self.started = None;
                None
            }
        }
    }

    /// 取消任务（关闭接收端）。
    pub fn cancel(&mut self) {
        self.rx = None;
        self.running = false;
        self.started = None;
    }

    /// 重置任务状态。
    pub fn reset(&mut self) {
        self.cancel();
    }
}

impl<T> Default for BackgroundTask<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn task_respects_minimum_load_time() {
        let (tx, rx) = mpsc::channel();
        let mut task = BackgroundTask::new();
        task.start(rx);

        // 立即发送结果
        tx.send("done").unwrap();

        // 在最小时间内不应该返回结果
        assert_eq!(task.poll(100), None);
        assert!(task.is_running());

        // 等待足够的时间后应该返回结果
        thread::sleep(Duration::from_millis(110));
        assert_eq!(task.poll(100), Some("done"));
        assert!(!task.is_running());
    }

    #[test]
    fn task_handles_delayed_completion() {
        let (tx, rx) = mpsc::channel();
        let mut task = BackgroundTask::new();
        task.start(rx);

        // 在单独的线程中延迟发送结果
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            tx.send("delayed").unwrap();
        });

        // 立即轮询应该返回 None
        assert_eq!(task.poll(0), None);

        // 等待足够的时间并再次轮询
        thread::sleep(Duration::from_millis(100));
        assert_eq!(task.poll(0), Some("delayed"));
        assert!(!task.is_running());
    }
}
