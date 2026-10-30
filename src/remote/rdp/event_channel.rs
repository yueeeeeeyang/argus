//! 桌面帧只保留最新一张，连接与失败等控制事件独立排队，UI 缓慢不阻塞网络线程。

use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender};
use futures::FutureExt as _;

use super::RdpSessionEvent;

/// 控制事件稀少且不可丢弃；帧不占用此队列。
const CONTROL_CAPACITY: usize = 8;

#[derive(Clone)]
pub(super) struct RdpEventSender {
    controls: Sender<RdpSessionEvent>,
    frame: Arc<Mutex<Option<RdpSessionEvent>>>,
    frame_wake: Sender<()>,
}

pub(crate) struct RdpEventReceiver {
    controls: Receiver<RdpSessionEvent>,
    frame: Arc<Mutex<Option<RdpSessionEvent>>>,
    frame_wake: Receiver<()>,
}

pub(super) fn event_channel() -> (RdpEventSender, RdpEventReceiver) {
    let (control_sender, controls) = async_channel::bounded(CONTROL_CAPACITY);
    let (frame_sender, frame_wake) = async_channel::bounded(1);
    let frame = Arc::new(Mutex::new(None));
    (
        RdpEventSender {
            controls: control_sender,
            frame: frame.clone(),
            frame_wake: frame_sender,
        },
        RdpEventReceiver {
            controls,
            frame,
            frame_wake,
        },
    )
}

impl RdpEventSender {
    /// 只替换未消费的桌面帧；锁损坏时返回错误，由 worker 显式终止。
    pub(super) fn send_frame(&self, event: RdpSessionEvent) -> anyhow::Result<bool> {
        if self.frame_wake.is_closed() {
            return Ok(false);
        }
        *self
            .frame
            .lock()
            .map_err(|_| anyhow::anyhow!("RDP 桌面帧状态已损坏"))? = Some(event);
        match self.frame_wake.try_send(()) {
            Ok(()) | Err(async_channel::TrySendError::Full(())) => Ok(true),
            Err(async_channel::TrySendError::Closed(())) => Ok(false),
        }
    }

    /// 连接状态与失败原因有序送达；调用方须并行轮询取消，不使用阻塞式发送。
    pub(super) async fn send(
        &self,
        event: RdpSessionEvent,
    ) -> Result<(), async_channel::SendError<RdpSessionEvent>> {
        if matches!(
            event,
            RdpSessionEvent::Failed { .. }
                | RdpSessionEvent::Closed { .. }
                | RdpSessionEvent::CertificateRequired { .. }
        ) {
            // 终态后不能再显示旧桌面帧；中毒锁必须作为可见的状态错误报告。
            match self.frame.lock() {
                Ok(mut frame) => *frame = None,
                Err(_) => return Err(async_channel::SendError(event)),
            }
        }
        self.controls.send(event).await
    }

    pub(super) fn control_sender(&self) -> Sender<RdpSessionEvent> {
        self.controls.clone()
    }
}

impl RdpEventReceiver {
    /// 优先接收控制事件，帧唤醒合并；此 future 不依赖 Tokio，可由 GPUI executor 轮询。
    pub(crate) async fn recv(&self) -> Result<RdpSessionEvent, async_channel::RecvError> {
        loop {
            match self.controls.try_recv() {
                Ok(event) => return Ok(event),
                Err(async_channel::TryRecvError::Closed) => return Err(async_channel::RecvError),
                Err(async_channel::TryRecvError::Empty) => {}
            }
            futures::select_biased! {
                event = self.controls.recv().fuse() => return event,
                wake = self.frame_wake.recv().fuse() => {
                    wake?;
                    let mut frame = self.frame.lock().map_err(|_| async_channel::RecvError)?;
                    if let Some(frame) = frame.take() { return Ok(frame); }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn recv_blocking(&self) -> Result<RdpSessionEvent, async_channel::RecvError> {
        futures::executor::block_on(self.recv())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pixel: u8) -> RdpSessionEvent {
        RdpSessionEvent::Frame {
            session_id: 1,
            width: 1,
            height: 1,
            bgra: vec![pixel; 4],
        }
    }

    #[test]
    fn slow_ui_keeps_only_latest_frame_and_preserves_control_order() {
        let (sender, receiver) = event_channel();
        for _ in 0..10000 {
            assert!(sender.send_frame(frame(1)).unwrap());
        }
        assert!(sender.send_frame(frame(2)).unwrap());
        assert_eq!(receiver.frame_wake.len(), 1);
        futures::executor::block_on(sender.send(RdpSessionEvent::Connected { session_id: 1 }))
            .unwrap();
        assert!(matches!(
            receiver.recv_blocking().unwrap(),
            RdpSessionEvent::Connected { .. }
        ));
        assert!(
            matches!(receiver.recv_blocking().unwrap(), RdpSessionEvent::Frame { bgra, .. } if bgra == vec![2;4])
        );
        assert!(receiver.frame.lock().unwrap().is_none());
    }

    #[test]
    fn terminal_event_discards_pending_frame_and_closed_ui_is_detected() {
        let (sender, receiver) = event_channel();
        assert!(sender.send_frame(frame(1)).unwrap());
        futures::executor::block_on(sender.send(RdpSessionEvent::Closed {
            session_id: 1,
            message: "已关闭".into(),
        }))
        .unwrap();
        assert!(matches!(
            receiver.recv_blocking().unwrap(),
            RdpSessionEvent::Closed { .. }
        ));
        assert!(receiver.frame.lock().unwrap().is_none());
        drop(receiver);
        assert!(!sender.send_frame(frame(2)).unwrap());
    }
}
