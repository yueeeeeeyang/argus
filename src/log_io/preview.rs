//! 预览只拥有有限的开头文本。搜索、分析和导出必须等待完整文件通过校验。

use super::encoding_detector::decode_log_bytes;
use crate::loader::workspace::PREFIX_BYTES;

const MAX_ROWS: usize = 512;
const MAX_COLUMNS: usize = 2048;

/// 只读首屏，独立于正式阅读句柄，避免把暂时的行数误用为全文行数。
#[derive(Debug, Clone)]
pub(crate) struct LogPreview {
    pub label: String,
    pub rows: std::sync::Arc<Vec<String>>,
}

impl LogPreview {
    /// 复制和解压阶段都可能截断末尾的多字节字符。优先在完整行处结束取样，
    /// 无换行的长行仅展示有界开头，避免在前台排版超长正文。
    pub(crate) fn new(label: String, bytes: &[u8], preferred: &str) -> Self {
        let bytes = &bytes[..bytes.len().min(PREFIX_BYTES)];
        let end = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
            let units = bytes.len() / 2;
            let offset = usize::from(bytes[0] == 0xfe);
            (0..units)
                .rev()
                .find(|&i| {
                    matches!(bytes[2 * i + offset], b'\r' | b'\n') && bytes[2 * i + 1 - offset] == 0
                })
                .map_or(units * 2, |i| (i + 1) * 2)
        } else {
            memchr::memrchr2(b'\r', b'\n', bytes).map_or_else(
                || match std::str::from_utf8(bytes) {
                    Err(error) if error.error_len().is_none() => error.valid_up_to(),
                    _ => bytes.len(),
                },
                |i| i + 1,
            )
        };
        let decoded = decode_log_bytes(&bytes[..end], preferred);
        let rows = decoded
            .text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .split_terminator('\n')
            .take(MAX_ROWS)
            .map(|line| line.chars().take(MAX_COLUMNS).collect())
            .collect();
        Self {
            label,
            rows: std::sync::Arc::new(rows),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_ignores_split_tail_and_preserves_empty_rows() {
        let preview = LogPreview::new("日志".into(), b"a\r\n\rb\n\xe4\xb8", "UTF-8");
        assert_eq!(*preview.rows, ["a", "", "b"]);
        let mut bytes = vec![0xfe, 0xff];
        for unit in "开始\r\n尾".encode_utf16() {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        bytes.pop();
        assert_eq!(
            *LogPreview::new("日志".into(), &bytes, "UTF-8").rows,
            ["开始"]
        );
        let wide = LogPreview::new("日志".into(), &vec![b'x'; PREFIX_BYTES], "UTF-8");
        assert_eq!(wide.rows[0].len(), MAX_COLUMNS);
        assert_eq!(
            LogPreview::new("日志".into(), &vec![b'\n'; PREFIX_BYTES], "UTF-8")
                .rows
                .len(),
            MAX_ROWS
        );
    }
}
