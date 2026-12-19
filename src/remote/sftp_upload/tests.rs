//! 验证流水线补充、短读短写、取消与失败，防止上传丢字节或重复写入。

use std::io::Cursor;

use super::*;
use crate::remote::transfer::{TransferDirection, test_reporter};
use crate::remote::worker::WorkerGuard;

mod server;

/// 模拟 libssh2：整段可能已排队，但每次只返回一包的确认长度。
struct PipelinedWriter<'a> {
    expected: &'a [u8],
    acknowledged: usize,
    offered: usize,
    writes: usize,
    interrupt_once: bool,
}

impl Write for PipelinedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert!(
            bytes.len() >= self.offered - self.acknowledged,
            "未确认前缀不能丢失"
        );
        assert_eq!(
            bytes.len(),
            (self.expected.len() - self.acknowledged).min(UPLOAD_WINDOW_BYTES),
            "每次确认后应补充新内容，不能等整窗排空才发送下一批"
        );
        assert_eq!(
            bytes,
            &self.expected[self.acknowledged..self.acknowledged + bytes.len()]
        );
        self.offered = self.acknowledged + bytes.len();
        self.writes += 1;
        if self.interrupt_once {
            self.interrupt_once = false;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let count = bytes.len().min(30_000);
        self.acknowledged += count;
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ShortReader<'a> {
    source: Cursor<&'a [u8]>,
    interrupt_once: bool,
}

impl Read for ShortReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.interrupt_once {
            self.interrupt_once = false;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let count = buffer.len().min(11_117);
        self.source.read(&mut buffer[..count])
    }
}

#[test]
fn upload_preserves_pending_prefix_across_refills_compaction_and_interruptions() {
    let content: Vec<u8> = (0..UPLOAD_WINDOW_BYTES * 3 + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    let mut reader = ShortReader {
        source: Cursor::new(content.as_slice()),
        interrupt_once: true,
    };
    let mut writer = PipelinedWriter {
        expected: &content,
        acknowledged: 0,
        offered: 0,
        writes: 0,
        interrupt_once: true,
    };
    let (mut progress, received) = test_reporter();
    progress
        .start_file("pipeline.bin", Some(content.len() as u64))
        .unwrap();
    upload_with_progress(
        &mut reader,
        &mut writer,
        content.len() as u64,
        &WorkerCancellation::default(),
        &mut progress,
    )
    .unwrap();
    assert_eq!(writer.acknowledged, content.len());
    assert!(writer.writes > 3);
    assert!(std::iter::from_fn(|| received.try_recv().ok()).all(|event| !event.is_complete));
    progress.finish_file().unwrap();
    let complete = received.try_recv().unwrap();
    assert_eq!(complete.transferred_bytes, content.len() as u64);
    assert!(complete.is_complete);
}

#[test]
fn upload_handles_empty_small_and_growing_files_without_padding() {
    for (size, hint) in [(0, 0), (1, 1), (1024, 1024), (100_003, 0)] {
        let content: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let mut output = Vec::new();
        let (mut progress, received) = test_reporter();
        progress.start_file("small.bin", Some(hint)).unwrap();
        upload_with_progress(
            &mut Cursor::new(&content),
            &mut output,
            hint,
            &WorkerCancellation::default(),
            &mut progress,
        )
        .unwrap();
        assert_eq!(output, content);
        progress.finish_file().unwrap();
        let complete = std::iter::from_fn(|| received.try_recv().ok())
            .last()
            .unwrap();
        assert_eq!(complete.transferred_bytes, size as u64);
        assert_eq!(complete.total_bytes, (size as u64 <= hint).then_some(hint));
    }
}

struct FailingWriter {
    failure: io::ErrorKind,
    accepted: usize,
}
impl Write for FailingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.accepted == 0 {
            self.accepted = bytes.len().min(7);
            return Ok(self.accepted);
        }
        if self.failure == io::ErrorKind::WriteZero {
            Ok(0)
        } else {
            Err(self.failure.into())
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn upload_propagates_write_failures_without_retrying_or_reporting_completion() {
    for failure in [
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::TimedOut,
        io::ErrorKind::WriteZero,
    ] {
        let (mut progress, received) = test_reporter();
        progress.start_file("broken.bin", Some(100)).unwrap();
        let mut writer = FailingWriter {
            failure,
            accepted: 0,
        };
        let error = upload_with_progress(
            &mut Cursor::new([0_u8; 100]),
            &mut writer,
            100,
            &WorkerCancellation::default(),
            &mut progress,
        )
        .unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), failure);
        assert_eq!(writer.accepted, 7);
        assert!(std::iter::from_fn(|| received.try_recv().ok()).all(|event| !event.is_complete));
    }
}

struct CancelledReader {
    guard: Option<WorkerGuard>,
    reads: usize,
}
impl Read for CancelledReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        assert_eq!(self.reads, 1, "取消后不得继续预读");
        drop(self.guard.take());
        buffer[0] = 1;
        Ok(1)
    }
}

#[test]
fn upload_cancellation_stops_prefetch_before_remote_write() {
    let (guard, cancellation) = WorkerGuard::new(1);
    let mut reader = CancelledReader {
        guard: Some(guard),
        reads: 0,
    };
    let mut output = Vec::new();
    let (mut progress, _) = test_reporter();
    assert!(
        upload_with_progress(
            &mut reader,
            &mut output,
            UPLOAD_WINDOW_BYTES as u64,
            &cancellation,
            &mut progress
        )
        .is_err()
    );
    assert_eq!(reader.reads, 1);
    assert!(output.is_empty());
}

#[test]
fn upload_propagates_local_read_and_progress_notification_errors() {
    let (mut progress, received) = test_reporter();
    progress.start_file("read.bin", Some(10)).unwrap();
    let mut output = Vec::new();
    let mut reader = io::repeat(1).take(10).chain(FailedRead);
    assert!(
        upload_with_progress(
            &mut reader,
            &mut output,
            10,
            &WorkerCancellation::default(),
            &mut progress
        )
        .is_err()
    );
    assert!(output.is_empty());
    assert!(std::iter::from_fn(|| received.try_recv().ok()).all(|event| !event.is_complete));

    // 首包已确认之后进度接收端失败，也必须中止，不能继续上传下一包。
    let mut progress = TransferReporter::new(TransferDirection::Upload, 1, |_| {
        Err(io::ErrorKind::BrokenPipe.into())
    });
    let mut writer = SlowWriter { writes: 0 };
    assert!(
        upload_with_progress(
            &mut Cursor::new([0_u8; 100]),
            &mut writer,
            100,
            &WorkerCancellation::default(),
            &mut progress
        )
        .is_err()
    );
    assert_eq!(writer.writes, 1);
}

struct FailedRead;
impl Read for FailedRead {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

struct SlowWriter {
    writes: usize,
}
impl Write for SlowWriter {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        std::thread::sleep(std::time::Duration::from_millis(110));
        Ok(1)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
