//! 文件职责：从映射中的超长行解码可见列，保留选择与搜索定位所需的原文偏移。
//! 创建日期：2026-12-17
//! 作者：Argus 开发团队

use std::ops::Range;

use anyhow::{Result, bail};
use encoding_rs::{CoderResult, Encoding, UTF_8};

use super::encoding_detector::detect_log_encoding;

/// 阅读区将每个制表符固定展开为四个空格，不按制表位对齐。
pub(crate) const TAB_COLUMNS: usize = 4;
/// 输出缓冲由解码器反复填充，避免为滚动位置之前的全部正文分配字符串。
const DECODE_BUFFER_BYTES: usize = 16 * 1024;

/// 与显示列相交的完整原文字符，位置以去除 BOM 后的解码正文为基准。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LineWindow {
    /// 保留原始制表符，渲染时再按可见范围展开和裁剪。
    pub(crate) text: String,
    /// 若首列落在制表符中间，返回该制表符实际开始的列。
    pub(crate) start_column: usize,
    /// 在完整 UTF-8 正文中的字节偏移，与源文件的编码和字节宽度无关。
    pub(crate) start_byte: usize,
}

impl LineWindow {
    /// 将整行显示列转换到当前片段，右边界由展开制表符后的实际正文截断。
    pub(crate) fn local_columns(&self, columns: &Range<usize>) -> Range<usize> {
        columns.start.saturating_sub(self.start_column)
            ..columns.end.saturating_sub(self.start_column)
    }

    /// 将全文搜索命中裁到当前原文片段，保留跨左右边界的部分命中。
    pub(crate) fn local_bytes(&self, bytes: &Range<usize>) -> Option<Range<usize>> {
        let start = bytes.start.saturating_sub(self.start_byte);
        let end = bytes
            .end
            .saturating_sub(self.start_byte)
            .min(self.text.len());
        (start < end).then_some(start..end)
    }
}

/// 按半开显示列区间解码一行。越过行尾时返回位于行尾的空窗口，倒置范围和未知编码返回错误。
/// 固定缓冲配合同一解码器保留跨批次字符，找到窗口右边界后无需扫描余下正文。
pub(crate) fn decode_line_window(
    bytes: &[u8],
    encoding_label: &str,
    columns: Range<usize>,
) -> Result<LineWindow> {
    if columns.start > columns.end {
        bail!("日志可见列范围无效");
    }
    let (encoding, mut offset) = if let Some(bom) = Encoding::for_bom(bytes) {
        bom
    } else if encoding_label.eq_ignore_ascii_case("UTF-8-lossy") {
        (UTF_8, 0)
    } else {
        let encoding = Encoding::for_label(encoding_label.trim().as_bytes())
            .ok_or_else(|| anyhow::anyhow!("无法识别日志行编码：{encoding_label}"))?;
        (encoding, 0)
    };
    let mut can_redetect = offset == 0;
    let mut decoder = encoding.new_decoder_without_bom_handling();
    let mut buffer = String::with_capacity(DECODE_BUFFER_BYTES);
    let mut window = LineWindow::default();
    let mut column = 0usize;
    while column < columns.end {
        buffer.clear();
        let (status, read, had_replacements) =
            decoder.decode_to_string(&bytes[offset..], &mut buffer, true);
        // 文件开头可能只有 ASCII，后面的 GBK 长行会被误判为 UTF-8。仅在实际损伤时复核一次，
        // 从行首重算 UTF-8 偏移与显示列，避免搜索命中和片段错位。显式 BOM 不允许被覆盖。
        if had_replacements && can_redetect {
            can_redetect = false;
            if let Some(repaired) = detect_log_encoding(bytes)
                && repaired != encoding
            {
                decoder = repaired.new_decoder_without_bom_handling();
                offset = 0;
                window = LineWindow::default();
                column = 0;
                continue;
            }
        }
        offset += read;
        if buffer.len() <= columns.start.saturating_sub(column) && !buffer.contains('\t') {
            // 不含制表符时字节数是显示列数上界，远跳可一次跳过整批字符。
            column += buffer.chars().count();
            window.start_column = column;
            window.start_byte += buffer.len();
        } else {
            for character in buffer.chars() {
                let width = if character == '\t' { TAB_COLUMNS } else { 1 };
                let next = column + width;
                if next <= columns.start {
                    window.start_column = next;
                    window.start_byte += character.len_utf8();
                } else if !columns.is_empty() {
                    window.text.push(character);
                }
                column = next;
                if column >= columns.end {
                    return Ok(window);
                }
            }
        }
        if status == CoderResult::InputEmpty {
            break;
        }
        if read == 0 && buffer.is_empty() {
            bail!("日志行解码未推进，无法读取可见列");
        }
    }
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_io::encoding_detector::decode_log_bytes_with_known_encoding;
    use encoding_rs::{BIG5, GB18030, GBK};

    /// 文件采样区全是 ASCII 时，后续 GBK 超长行仍应与整行搜索返回同样的中文、列号及字节位置。
    #[test]
    fn repairs_misdetected_gbk_after_multiple_ascii_buffers() {
        let prefix = "a".repeat(5 * DECODE_BUFFER_BYTES);
        let text = format!("{prefix}定时任务同步党组织人员信息开始");
        let (bytes, _, errors) = GBK.encode(&text);
        assert!(!errors);
        let searched = decode_log_bytes_with_known_encoding(&bytes, "UTF-8", "UTF-8");
        assert_eq!(searched.text, text);
        let start = prefix.len() + 4;
        let window = decode_line_window(&bytes, "UTF-8", start..start + 2).unwrap();
        assert_eq!(window.text, "同步");
        assert_eq!(window.start_column, start);
        let hit = searched.text.find("同步").unwrap();
        assert_eq!(window.start_byte, hit);
        assert_eq!(window.local_bytes(&(hit..hit + "同步".len())), Some(0..6));
    }

    /// 显式 UTF-8 BOM 后的非法字节即使可被 GBK 解释，也不能推翻文件声明。
    #[test]
    fn malformed_line_with_bom_preserves_declared_encoding() {
        let bytes = b"\xef\xbb\xbf\xc4\xe3\xba\xc3";
        let window = decode_line_window(bytes, "GBK", 0..10).unwrap();
        assert_eq!(window.text, String::from_utf8_lossy(&bytes[3..]));
        assert_eq!(window.start_byte, 0);
    }

    /// 横滚切进制表符时必须保留完整字符，搜索与选择仍按未展开正文定位。
    #[test]
    fn tab_overlap_preserves_raw_text_and_utf8_position() {
        let text = "汉🌊\t尾\t后";
        let window = decode_line_window(text.as_bytes(), "UTF-8", 4..8).unwrap();
        assert_eq!(window.text, "\t尾\t");
        assert_eq!(window.start_column, 2);
        assert_eq!(window.start_byte, "汉🌊".len());
        let after = decode_line_window(text.as_bytes(), "UTF-8", 6..7).unwrap();
        assert_eq!(after.text, "尾");
        assert_eq!(after.start_byte, "汉🌊\t".len());
        assert_eq!(after.start_column, 6);
    }

    /// 多轮输出后命中位置应与整行解码相同，即使中文和代理对刚好位于解码缓冲边缘。
    #[test]
    fn far_window_crosses_multiple_buffers_and_respects_bom() {
        let prefix = "x".repeat(DECODE_BUFFER_BYTES * 5 - 1);
        let text = format!("{prefix}🌊中尾");
        let columns = prefix.len()..prefix.len() + 2;
        let mut utf8 = vec![0xef, 0xbb, 0xbf];
        utf8.extend_from_slice(text.as_bytes());
        let le = "\u{feff}"
            .encode_utf16()
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        let be = "\u{feff}"
            .encode_utf16()
            .chain(text.encode_utf16())
            .flat_map(u16::to_be_bytes)
            .collect();
        for bytes in [utf8, le, be] {
            let window = decode_line_window(&bytes, "GBK", columns.clone()).unwrap();
            assert_eq!(window.text, "🌊中");
            assert_eq!(window.start_column, prefix.len());
            assert_eq!(window.start_byte, prefix.len());
        }
    }

    /// 传统中文编码的源字节位置不同于 UTF-8，窗口偏移必须可直接用于搜索结果高亮。
    #[test]
    fn chinese_encodings_report_decoded_byte_positions() {
        let prefix = "字".repeat(DECODE_BUFFER_BYTES);
        for encoding in [GBK, GB18030, BIG5] {
            let text = format!("{prefix}中文");
            let (bytes, _, errors) = encoding.encode(&text);
            assert!(!errors);
            let start = prefix.chars().count();
            let window = decode_line_window(&bytes, encoding.name(), start..start + 2).unwrap();
            assert_eq!(window.text, "中文");
            assert_eq!(window.start_byte, prefix.len());
            assert_eq!(window.start_column, start);
        }
    }

    /// 空行、空列和横向越过行尾不产生伪字符；非法范围与未知编码应明确报错。
    #[test]
    fn boundary_and_error_cases_are_explicit() {
        assert_eq!(
            decode_line_window(&[], "UTF-8", 1..9).unwrap(),
            LineWindow::default()
        );
        assert!(
            decode_line_window(b"a\tb", "UTF-8", 2..2)
                .unwrap()
                .text
                .is_empty()
        );
        let end = decode_line_window("汉\t".as_bytes(), "UTF-8", 7..usize::MAX).unwrap();
        assert_eq!(end.text, "");
        assert_eq!(end.start_column, 5);
        assert_eq!(end.start_byte, 4);
        let invalid = Range { start: 3, end: 2 };
        assert!(decode_line_window(b"abc", "UTF-8", invalid).is_err());
        assert!(decode_line_window(b"abc", "unknown", 0..1).is_err());
        let damaged = decode_line_window(b"a\xffb", "UTF-8-lossy", 2..3).unwrap();
        assert_eq!(damaged.text, "b");
        assert_eq!(damaged.start_byte, 4);
    }
}
