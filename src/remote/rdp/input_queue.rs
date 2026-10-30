//! RDP 输入队列有界且保序；连续移动合并，无法保留可靠输入时明确终止会话。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use tokio::sync::Notify;
#[cfg(test)]
use tokio::sync::mpsc;

use super::RdpInputCommand;

/// 限制积压输入条数；单条文本另有字节限制，避免一个事件绕开内存边界。
const INPUT_QUEUE_CAPACITY: usize = 1024;
const INPUT_TEXT_MAX_BYTES: usize = 4096;

struct InputQueue {
    commands: Mutex<VecDeque<RdpInputCommand>>,
    wake: Notify,
    closed: AtomicBool,
    failed: AtomicBool,
}

/// UI 的非阻塞输入入口；关闭信号独立于容量和普通命令。
pub(crate) struct RdpInputHandle {
    queue: Arc<InputQueue>,
}

/// 后台串行读取可靠输入，只有尾部连续鼠标移动允许合并。
pub(crate) struct RdpInputReceiver {
    queue: Arc<InputQueue>,
}

pub(super) fn input_channel() -> (RdpInputHandle, RdpInputReceiver) {
    let queue = Arc::new(InputQueue {
        commands: Mutex::new(VecDeque::new()),
        wake: Notify::new(),
        closed: AtomicBool::new(false),
        failed: AtomicBool::new(false),
    });
    (
        RdpInputHandle {
            queue: queue.clone(),
        },
        RdpInputReceiver { queue },
    )
}

impl RdpInputHandle {
    /// 可靠事件无法入队时标记失败，worker 会断开并显示错误，不让丢失释放事件继续影响远端。
    pub(crate) fn send(&self, command: RdpInputCommand) -> bool {
        if matches!(command, RdpInputCommand::Close) {
            self.queue.closed.store(true, Ordering::Release);
            self.queue.wake.notify_one();
            return true;
        }
        if self.queue.closed.load(Ordering::Acquire) || self.queue.failed.load(Ordering::Acquire) {
            return false;
        }
        let text_size = match &command {
            RdpInputCommand::KeyDown { key, key_char, .. } => key
                .len()
                .saturating_add(key_char.as_ref().map_or(0, String::len)),
            RdpInputCommand::KeyUp { key, .. } => key.len(),
            _ => 0,
        };
        if text_size > INPUT_TEXT_MAX_BYTES {
            self.fail();
            return false;
        }
        let Ok(mut commands) = self.queue.commands.lock() else {
            self.fail();
            return false;
        };
        if let (
            Some(RdpInputCommand::MouseMove {
                modifiers: previous,
                ..
            }),
            RdpInputCommand::MouseMove {
                modifiers: next, ..
            },
        ) = (commands.back(), &command)
            && previous == next
        {
            *commands.back_mut().expect("刚确认队尾存在") = command;
        } else {
            if commands.len() == INPUT_QUEUE_CAPACITY {
                self.fail();
                return false;
            }
            commands.push_back(command);
        }
        drop(commands);
        self.queue.wake.notify_one();
        true
    }

    fn fail(&self) {
        self.queue.failed.store(true, Ordering::Release);
        self.queue.wake.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn test_channel() -> (Self, RdpInputReceiver) {
        input_channel()
    }
}

impl Drop for RdpInputHandle {
    fn drop(&mut self) {
        // Close 不入队且恒定成功，共用同一个关闭路径，不能被输入积压阻挡。
        self.send(RdpInputCommand::Close);
    }
}

impl RdpInputReceiver {
    /// 独立检测过载/关闭，使 worker 等待 IronRDP 队列时仍能及时终止。
    pub(super) fn ensure_open(&self) -> Result<bool> {
        if self.queue.failed.load(Ordering::Acquire) {
            bail!("RDP 输入积压或文本大小超过安全上限，已断开连接以避免远端按键状态失真");
        }
        Ok(!self.queue.closed.load(Ordering::Acquire))
    }

    pub(super) async fn recv(&self) -> Result<Option<RdpInputCommand>> {
        loop {
            if !self.ensure_open()? {
                return Ok(None);
            }
            let command = self
                .queue
                .commands
                .lock()
                .map_err(|_| anyhow::anyhow!("RDP 输入队列状态已损坏"))?
                .pop_front();
            if command.is_some() {
                return Ok(command);
            }
            self.queue.wake.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn try_recv(
        &self,
    ) -> std::result::Result<RdpInputCommand, mpsc::error::TryRecvError> {
        if self.ensure_open().ok() != Some(true) {
            return Err(mpsc::error::TryRecvError::Disconnected);
        }
        self.queue
            .commands
            .lock()
            .map_err(|_| mpsc::error::TryRecvError::Disconnected)?
            .pop_front()
            .ok_or(mpsc::error::TryRecvError::Empty)
    }
}

impl Drop for RdpInputReceiver {
    fn drop(&mut self) {
        self.queue.closed.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::rdp::RdpKeyModifiers;

    fn movement(x: u16) -> RdpInputCommand {
        RdpInputCommand::MouseMove {
            x,
            y: 0,
            modifiers: RdpKeyModifiers::default(),
        }
    }

    #[test]
    fn moves_coalesce_without_reordering_reliable_events() {
        let (input, receiver) = input_channel();
        for x in 0..10_000 {
            assert!(input.send(movement(x)));
        }
        assert_eq!(input.queue.commands.lock().unwrap().len(), 1);
        assert!(input.send(RdpInputCommand::ReleaseAll));
        assert!(input.send(movement(20)));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            RdpInputCommand::MouseMove { x: 9999, .. }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            RdpInputCommand::ReleaseAll
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            RdpInputCommand::MouseMove { x: 20, .. }
        ));
    }

    #[test]
    fn overload_is_bounded_and_close_bypasses_full_queue() {
        let (input, receiver) = input_channel();
        for _ in 0..INPUT_QUEUE_CAPACITY {
            assert!(input.send(RdpInputCommand::ReleaseAll));
        }
        assert!(!input.send(RdpInputCommand::ReleaseAll));
        assert_eq!(
            input.queue.commands.lock().unwrap().len(),
            INPUT_QUEUE_CAPACITY
        );
        assert!(
            receiver
                .ensure_open()
                .unwrap_err()
                .to_string()
                .contains("已断开")
        );
        let (input, receiver) = input_channel();
        for _ in 0..INPUT_QUEUE_CAPACITY {
            assert!(input.send(RdpInputCommand::ReleaseAll));
        }
        drop(input);
        assert!(!receiver.ensure_open().unwrap());
    }

    #[test]
    fn oversized_text_cannot_bypass_queue_memory_limit() {
        let (input, receiver) = input_channel();
        assert!(!input.send(RdpInputCommand::KeyDown {
            key: "a".into(),
            key_char: Some("a".repeat(INPUT_TEXT_MAX_BYTES)),
            modifiers: RdpKeyModifiers::default()
        }));
        assert!(receiver.ensure_open().is_err());
        assert!(input.queue.commands.lock().unwrap().is_empty());
    }
}
