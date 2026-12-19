//! SFTP 上传持续补充发送窗口，让 libssh2 的预发送流水线覆盖网络往返等待。

use std::io::{self, Read, Write};

use anyhow::Result;

use super::transfer::TransferReporter;
use super::worker::WorkerCancellation;

/// 最大在途窗口：8 MiB 可覆盖约千兆链路 60 ms 的带宽时延积，不随文件大小增长。
const UPLOAD_WINDOW_BYTES: usize = 8 * 1024 * 1024;
/// 小文件按大小缩减内存；至少容纳一个常见 SFTP 数据包，兼顾传输中增长的文件。
const MIN_UPLOAD_WINDOW_BYTES: usize = 32 * 1024;

/// 持续向写入器提供尚未确认的连续前缀及新数据，返回前等待所有字节确认。
///
/// `file_size` 仅用于缩减小文件缓冲；流仍读到 EOF，支持短读及元数据之后的文件增长。
/// libssh2 可能已缓存短写返回之后的字节，必须保持该前缀内容与顺序，不能重发或 seek。
/// 读写失败、进度通道关闭或取消立即返回错误；文件关闭及完成通知由调用方负责。
pub(super) fn upload_with_progress(
    reader: &mut impl Read,
    writer: &mut impl Write,
    file_size: u64,
    cancellation: &WorkerCancellation,
    progress: &mut TransferReporter,
) -> Result<()> {
    let window_size =
        (file_size.min(UPLOAD_WINDOW_BYTES as u64) as usize).max(MIN_UPLOAD_WINDOW_BYTES);
    // 双窗口空间使连续短写只推进游标；尾部用尽才移动未确认前缀，避免每个 ACK 搬移整窗。
    let mut buffer = vec![0_u8; window_size * 2];
    let mut start = 0;
    let mut end = 0;
    let mut is_eof = false;
    loop {
        cancellation.ensure_active()?;
        if !is_eof {
            if start + window_size > buffer.len() {
                buffer.copy_within(start..end, 0);
                end -= start;
                start = 0;
            }
            while end - start < window_size {
                cancellation.ensure_active()?;
                match reader.read(&mut buffer[end..start + window_size]) {
                    Ok(0) => {
                        is_eof = true;
                        break;
                    }
                    Ok(count) => end += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if start == end {
            return Ok(());
        }
        cancellation.ensure_active()?;
        match writer.write(&buffer[start..end]) {
            Ok(0) => {
                return Err(
                    io::Error::new(io::ErrorKind::WriteZero, "SFTP 上传写入未取得进展").into(),
                );
            }
            Ok(count) => {
                start += count;
                // 只统计写入器返回的已确认字节，预读取或底层预发送都不计入进度。
                progress.advance(count)?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
