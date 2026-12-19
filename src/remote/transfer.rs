//! 文件传输的字节计数与限频通知；只统计写入成功的字节，不把读取或排队当作完成。

use std::io::{self, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::AsyncWrite;

use super::worker::WorkerCancellation;

/// 中间通知限频，避免分块数直接决定主线程刷新频率。
const TRANSFER_UPDATE_INTERVAL: Duration = Duration::from_millis(100);
/// 同步传输复用固定缓冲，不随文件大小增加内存。
const TRANSFER_BUFFER_SIZE: usize = 64 * 1024;

/// 用户发起的文件传输方向。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TransferDirection {
    Upload,
    Download,
}

impl TransferDirection {
    /// 返回进度面板使用的中文方向名称。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Upload => "上传",
            Self::Download => "下载",
        }
    }
}

/// 当前文件的累计进度；文件序号同时说明批量任务进展。
#[derive(Clone, Debug)]
pub(crate) struct FileTransferProgress {
    /// 上传或下载。
    pub direction: TransferDirection,
    /// 当前文件的展示名。
    pub file_name: String,
    /// 当前文件序号，从 1 开始。
    pub file_index: usize,
    /// 本次命令选中的文件总数。
    pub file_count: usize,
    /// 当前文件已经成功写入的字节数。
    pub transferred_bytes: u64,
    /// 当前文件总大小；未知或源文件增长超出初始大小时为空。
    pub total_bytes: Option<u64>,
    /// 当前文件自开始传输以来的平均字节速率。
    pub bytes_per_second: f64,
    /// 本地提交或协议结束已成功，不能仅凭字节数推断。
    pub is_complete: bool,
}

impl FileTransferProgress {
    /// 元数据缺失时不猜测百分比；空文件只有提交完成后才显示完成。
    pub(crate) fn fraction(&self) -> Option<f32> {
        if self.is_complete {
            return Some(1.0);
        }
        self.total_bytes.map(|total| {
            if total == 0 {
                0.0
            } else {
                (self.transferred_bytes as f64 / total as f64).min(1.0) as f32
            }
        })
    }
}

/// 单个操作独占的计数器；串行文件共用序号，切换文件后重置计时。
pub(super) struct TransferReporter {
    publish: Box<dyn FnMut(FileTransferProgress) -> io::Result<()> + Send>,
    progress: FileTransferProgress,
    started_at: Instant,
    reported_at: Instant,
}

impl TransferReporter {
    /// 按方向和文件总数构造计数器；由调用方注入通知边界，报告器不依赖会话事件类型。
    pub(super) fn new(
        direction: TransferDirection,
        file_count: usize,
        publish: impl FnMut(FileTransferProgress) -> io::Result<()> + Send + 'static,
    ) -> Self {
        let now = Instant::now();
        Self {
            publish: Box::new(publish),
            started_at: now,
            reported_at: now,
            progress: FileTransferProgress {
                direction,
                file_name: String::new(),
                file_index: 0,
                file_count,
                transferred_bytes: 0,
                total_bytes: None,
                bytes_per_second: 0.0,
                is_complete: false,
            },
        }
    }

    /// 使用文件名及可选大小开始计时并立即通知 UI；接收端关闭返回错误并终止传输。
    pub(super) fn start_file(
        &mut self,
        file_name: &str,
        total_bytes: Option<u64>,
    ) -> io::Result<()> {
        self.started_at = Instant::now();
        self.progress.file_name = file_name.to_string();
        self.progress.file_index += 1;
        self.progress.transferred_bytes = 0;
        self.progress.total_bytes = total_bytes;
        self.progress.is_complete = false;
        self.emit(self.started_at)
    }

    /// 累加本次成功写入字节；高吞吐时每秒最多通知十次，通知失败向上传播。
    pub(super) fn advance(&mut self, bytes: usize) -> io::Result<()> {
        self.set_transferred(self.progress.transferred_bytes.saturating_add(bytes as u64))
    }

    /// 设置 SMB 服务端已确认的累计字节数；排队分块不计入，通知失败向上传播。
    pub(super) fn set_transferred(&mut self, bytes: u64) -> io::Result<()> {
        self.progress.transferred_bytes = bytes;
        if self.progress.total_bytes.is_some_and(|total| bytes > total) {
            self.progress.total_bytes = None;
        }
        let now = Instant::now();
        if now.duration_since(self.reported_at) >= TRANSFER_UPDATE_INTERVAL {
            self.emit(now)?;
        }
        Ok(())
    }

    /// 仅在协议关闭或本地原子提交成功后发送完成通知；接收端关闭返回错误。
    pub(super) fn finish_file(&mut self) -> io::Result<()> {
        self.progress.is_complete = true;
        self.emit(Instant::now())
    }

    /// 根据单调时钟计算平均速度并发送快照，接收端关闭时明确报告失败。
    fn emit(&mut self, now: Instant) -> io::Result<()> {
        let seconds = now.duration_since(self.started_at).as_secs_f64();
        self.progress.bytes_per_second = if seconds > 0.0 {
            self.progress.transferred_bytes as f64 / seconds
        } else {
            0.0
        };
        self.reported_at = now;
        (self.publish)(self.progress.clone())
    }
}

/// 有界流式复制，每次实际写入后计数；取消或读写失败不会报告完成。
pub(super) fn copy_with_progress(
    reader: &mut impl Read,
    writer: &mut impl Write,
    cancellation: &WorkerCancellation,
    progress: &mut TransferReporter,
) -> anyhow::Result<()> {
    let mut buffer = [0_u8; TRANSFER_BUFFER_SIZE];
    loop {
        cancellation.ensure_active()?;
        let count = match reader.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(());
        }
        let mut written = 0;
        while written < count {
            cancellation.ensure_active()?;
            match writer.write(&buffer[written..count]) {
                Ok(0) => {
                    return Err(
                        io::Error::new(io::ErrorKind::WriteZero, "文件传输写入未取得进展").into(),
                    );
                }
                Ok(count) => {
                    written += count;
                    progress.advance(count)?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// SVN 异步写入适配器，按 AsyncWrite 实际接受的字节统计进度。
pub(super) struct TransferWriter<'a, W> {
    /// 实际异步文件写入器。
    pub writer: W,
    /// 与当前文件绑定的报告器，不延长到下一文件。
    pub progress: &'a mut TransferReporter,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for TransferWriter<'_, W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.writer).poll_write(cx, bytes) {
            Poll::Ready(Ok(count)) => Poll::Ready(this.progress.advance(count).map(|()| count)),
            other => other,
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_shutdown(cx)
    }
}

#[cfg(test)]
pub(super) fn test_reporter() -> (
    TransferReporter,
    async_channel::Receiver<FileTransferProgress>,
) {
    let (sender, receiver) = async_channel::unbounded();
    let reporter = TransferReporter::new(TransferDirection::Download, 1, move |progress| {
        sender
            .send_blocking(progress)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "测试进度接收端已关闭"))
    });
    (reporter, receiver)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn receive(receiver: &async_channel::Receiver<FileTransferProgress>) -> FileTransferProgress {
        receiver.try_recv().unwrap()
    }

    #[test]
    fn transfer_reports_actual_bytes_file_index_completion_and_average_speed() {
        let (mut reporter, receiver) = test_reporter();
        reporter.progress.file_count = 2;
        reporter.start_file("first.log", Some(8)).unwrap();
        assert_eq!(receive(&receiver).fraction(), Some(0.0));
        let mut output = Vec::new();
        copy_with_progress(
            &mut Cursor::new(b"contents"),
            &mut output,
            &WorkerCancellation::default(),
            &mut reporter,
        )
        .unwrap();
        assert_eq!(output, b"contents");
        assert!(!reporter.progress.is_complete);
        reporter
            .emit(reporter.started_at + Duration::from_secs(2))
            .unwrap();
        let progress = receive(&receiver);
        assert_eq!(progress.transferred_bytes, 8);
        assert_eq!(progress.bytes_per_second, 4.0);
        reporter.finish_file().unwrap();
        assert!(receive(&receiver).is_complete);
        reporter.start_file("empty.log", Some(0)).unwrap();
        let progress = receive(&receiver);
        assert_eq!(progress.file_index, 2);
        assert_eq!(progress.file_count, 2);
        assert_eq!(progress.fraction(), Some(0.0));
        assert_eq!(progress.bytes_per_second, 0.0);
        reporter.finish_file().unwrap();
        assert_eq!(receive(&receiver).fraction(), Some(1.0));
    }

    #[test]
    fn transfer_throttles_updates_and_handles_unknown_or_growing_sizes() {
        let (mut reporter, receiver) = test_reporter();
        reporter.start_file("unknown.log", None).unwrap();
        assert_eq!(receive(&receiver).fraction(), None);
        reporter.set_transferred(8).unwrap();
        assert!(receiver.try_recv().is_err());
        reporter.reported_at -= Duration::from_secs(1);
        reporter.set_transferred(16).unwrap();
        assert_eq!(receive(&receiver).transferred_bytes, 16);
        reporter.start_file("growing.log", Some(1)).unwrap();
        receive(&receiver);
        reporter.advance(2).unwrap();
        assert_eq!(reporter.progress.total_bytes, None);
        assert_eq!(reporter.progress.fraction(), None);
    }

    struct FailingWriter {
        accepted: usize,
    }
    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.accepted > 0 {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            let count = bytes.len().min(2);
            self.accepted += count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn transfer_counts_only_successful_partial_writes_and_never_completes_on_failure() {
        let (mut reporter, receiver) = test_reporter();
        reporter.start_file("broken.log", Some(8)).unwrap();
        receive(&receiver);
        let mut writer = FailingWriter { accepted: 0 };
        assert!(
            copy_with_progress(
                &mut Cursor::new(b"contents"),
                &mut writer,
                &WorkerCancellation::default(),
                &mut reporter
            )
            .is_err()
        );
        assert_eq!(reporter.progress.transferred_bytes, 2);
        assert!(!reporter.progress.is_complete);
        let (guard, cancellation) = super::super::worker::WorkerGuard::new(1);
        drop(guard);
        let mut output = Vec::new();
        assert!(
            copy_with_progress(
                &mut Cursor::new(b"contents"),
                &mut output,
                &cancellation,
                &mut reporter
            )
            .is_err()
        );
        assert!(output.is_empty());
        assert!(!reporter.progress.is_complete);
        drop(receiver);
        assert!(reporter.start_file("closed.log", Some(0)).is_err());
    }

    #[tokio::test]
    async fn transfer_async_writer_counts_accepted_bytes_without_marking_commit_complete() {
        use tokio::io::AsyncWriteExt;
        let (mut reporter, receiver) = test_reporter();
        reporter.start_file("async.log", Some(5)).unwrap();
        receive(&receiver);
        let mut writer = TransferWriter {
            writer: tokio::io::sink(),
            progress: &mut reporter,
        };
        writer.write_all(b"hello").await.unwrap();
        writer.flush().await.unwrap();
        assert_eq!(reporter.progress.transferred_bytes, 5);
        assert!(!reporter.progress.is_complete);
    }
}
