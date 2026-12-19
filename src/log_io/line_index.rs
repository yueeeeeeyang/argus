//! 文件职责：在只读日志映射上建立稀疏行索引，并提供共享换行规则的顺序扫描。
//! 创建日期：2026-06-09
//! 修改日期：2026-12-17
//! 作者：Argus 开发团队
//! 主要功能：按块汇总已结束的行，按需还原局部行偏移，避免每个换行常驻一条索引。

use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Result, bail};
use memchr::memchr2_iter;

use crate::log_io::mmap_backend::MappedLogFile;

/// 偶数字节块不会劈开 UTF-16 码元。即使每字节都是换行，局部偏移表也至多有 65536 项。
const LINE_INDEX_BLOCK_BYTES: usize = 64 * 1024;
/// 同时保留相邻两块，往返滚动跨越块边界时无需重复解析。
const CACHED_BLOCKS: usize = 2;

/// 单行在文件中的字节范围，不包含 LF、CRLF 或 CR 行尾。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LineIndexEntry {
    /// 行正文起始字节偏移。
    pub offset: u64,
    /// 行正文字节长度，不包含换行符。
    pub byte_len: u32,
}

impl LineIndexEntry {
    /// 将正文的半开字节区间转换为分页读取范围，超出单行表示上限时拒绝截断。
    fn from_offsets(start: usize, end: usize) -> Result<Self> {
        let byte_len = u32::try_from(end - start)
            .map_err(|_| anyhow::anyhow!("单行日志超过 4GB，当前分页索引暂不支持如此长的单行"))?;
        Ok(Self {
            offset: start as u64,
            byte_len,
        })
    }
}

/// 摘要按行结束位置归块，跨越许多块的长行也只需在结束块内找一次换行。
#[derive(Clone, Copy, Debug)]
struct BlockSummary {
    /// 本块首个结束行的起点，可能在前面的块中，也可能跳过块首的 LF。
    first_offset: usize,
    /// 截至本块结束的累计行数，允许连续多个无换行块具有相同值。
    end_line: usize,
}

#[derive(Debug)]
struct CachedBlock {
    first_line: usize,
    entries: Vec<LineIndexEntry>,
}

impl CachedBlock {
    /// 只对位于该块内的零基行号返回精确的字节范围。
    fn get(&self, line_number: usize) -> Option<LineIndexEntry> {
        let local = line_number.checked_sub(self.first_line)?;
        self.entries.get(local).copied()
    }
}

/// 持有与分页文档相同的只读映射，克隆时共享不可变摘要与有界偏移缓存。
#[derive(Clone, Debug)]
pub(crate) struct LineIndex {
    mapped: Arc<MappedLogFile>,
    encoding: NewlineEncoding,
    blocks: Arc<[BlockSummary]>,
    longest: (usize, u32),
    cache: Arc<Mutex<VecDeque<CachedBlock>>>,
}

impl LineIndex {
    /// 返回准确总行数，末尾换行不产生额外空行。
    pub(crate) fn len(&self) -> usize {
        self.blocks.last().map_or(0, |block| block.end_line)
    }

    /// 返回索引是否为空。
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 返回最先出现的最长行下标。
    #[cfg(test)]
    pub(crate) fn longest_line_index(&self) -> usize {
        self.longest.0
    }

    /// 返回最长行的原始字节长度，避免渲染时访问映射。
    pub(crate) fn longest_line_byte_len(&self) -> u32 {
        self.longest.1
    }

    /// 从零基行号定位正文范围，越界返回空。缓存未命中时二分查找结束块并在锁外恢复行偏移。
    pub(crate) fn get(&self, line_number: usize) -> Option<LineIndexEntry> {
        if line_number >= self.len() {
            return None;
        }
        {
            let cache = self.cache.lock().expect("日志行偏移缓存锁已损坏");
            if let Some(entry) = cache.iter().rev().find_map(|block| block.get(line_number)) {
                return Some(entry);
            }
        }

        let index = self
            .blocks
            .partition_point(|block| block.end_line <= line_number);
        let summary = self.blocks[index];
        let first_line = self.blocks[..index]
            .last()
            .map_or(0, |block| block.end_line);
        let mut entries = Vec::with_capacity(summary.end_line - first_line);
        // 同一不可变映射在创建摘要时已校验所有行长，本次只还原其中一个块。
        scan_block(
            self.mapped.as_slice(),
            self.encoding,
            index * LINE_INDEX_BLOCK_BYTES,
            summary.first_offset,
            |entry| {
                entries.push(entry);
                Ok(true)
            },
        )
        .expect("只读日志的行范围在建索引时已经校验")
        .expect("完整恢复行偏移时不提前停止");

        let entry = entries[line_number - first_line];
        let mut cache = self.cache.lock().expect("日志行偏移缓存锁已损坏");
        // 并发搜索与预取可能同时恢复同一块，只发布一次，避免挤掉另一块。
        if !cache.iter().any(|block| block.first_line == first_line) {
            if cache.len() == CACHED_BLOCKS {
                cache.pop_front();
            }
            cache.push_back(CachedBlock {
                first_line,
                entries,
            });
        }
        Some(entry)
    }
}

/// 从分页文档持有的只读映射建立行索引，按编码识别换行。取消或行长溢出时不发布部分摘要。
pub(crate) fn build_line_index_with_encoding_and_cancel(
    mapped: Arc<MappedLogFile>,
    encoding_label: &str,
    cancel_flag: &AtomicBool,
) -> Result<LineIndex> {
    let encoding = NewlineEncoding::from_label(encoding_label);
    let mut blocks = Vec::with_capacity(mapped.len().div_ceil(LINE_INDEX_BLOCK_BYTES));
    let mut longest = (0, 0);
    scan_lines(
        mapped.as_slice(),
        encoding,
        cancel_flag,
        |line_number, entry| {
            if entry.byte_len > longest.1 {
                longest = (line_number, entry.byte_len);
            }
            Ok(true)
        },
        |block| blocks.push(block),
    )?;
    Ok(LineIndex {
        mapped,
        encoding,
        blocks: blocks.into(),
        longest,
        cache: Arc::new(Mutex::new(VecDeque::with_capacity(CACHED_BLOCKS))),
    })
}

/// 按零基行号顺序访问指定编码的正文范围，不构建索引。回调返回 false 时正常停止，
/// 取消、单行溢出或回调失败时将错误交还调用方。
pub(crate) fn for_each_line_span(
    mapped: &MappedLogFile,
    encoding_label: &str,
    cancel_flag: &AtomicBool,
    visit: impl FnMut(usize, LineIndexEntry) -> Result<bool>,
) -> Result<()> {
    scan_lines(
        mapped.as_slice(),
        NewlineEncoding::from_label(encoding_label),
        cancel_flag,
        visit,
        |_| {},
    )
}

/// 逐块推进首行起点和累计行数，只有完整处理的块才能生成摘要。无换行长行也按块响应取消。
fn scan_lines(
    bytes: &[u8],
    encoding: NewlineEncoding,
    cancel_flag: &AtomicBool,
    mut visit: impl FnMut(usize, LineIndexEntry) -> Result<bool>,
    mut finish_block: impl FnMut(BlockSummary),
) -> Result<()> {
    let mut first_offset = 0;
    let mut line_number = 0;
    for start in (0..bytes.len()).step_by(LINE_INDEX_BLOCK_BYTES) {
        if cancel_flag.load(Ordering::Relaxed) {
            bail!("日志行索引扫描已取消");
        }
        let next = scan_block(bytes, encoding, start, first_offset, |entry| {
            let keep_scanning = visit(line_number, entry)?;
            line_number += 1;
            Ok(keep_scanning)
        })?;
        let Some(next) = next else {
            return Ok(());
        };
        finish_block(BlockSummary {
            first_offset,
            end_line: line_number,
        });
        first_offset = next;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum NewlineEncoding {
    Byte,
    Utf16Le,
    Utf16Be,
}

impl NewlineEncoding {
    /// 仅 UTF-16 需要按码元过滤换行候选，其余受支持编码的换行都使用单字节。
    fn from_label(label: &str) -> Self {
        if label.eq_ignore_ascii_case("UTF-16LE") {
            Self::Utf16Le
        } else if label.eq_ignore_ascii_case("UTF-16BE") {
            Self::Utf16Be
        } else {
            Self::Byte
        }
    }

    /// 验证候选字节所属码元，并返回行尾起点和整个换行后的偏移。跨块 CRLF 由 CR 归属块处理。
    fn line_break(self, bytes: &[u8], candidate: usize) -> Option<(usize, usize)> {
        let (start, lf): (usize, &[u8]) = match self {
            Self::Byte => (candidate, b"\n"),
            Self::Utf16Le
                if candidate.is_multiple_of(2) && bytes.get(candidate + 1) == Some(&0) =>
            {
                (candidate, b"\n\0")
            }
            Self::Utf16Be if !candidate.is_multiple_of(2) && bytes[candidate - 1] == 0 => {
                (candidate - 1, b"\0\n")
            }
            _ => return None,
        };
        let mut next = start + lf.len();
        if bytes[candidate] == b'\r' && bytes[next..].starts_with(lf) {
            next += lf.len();
        }
        Some((start, next))
    }
}

/// 扫描一个固定字节块并返回下一行起点。回调要求停止时返回空，非法行长和回调错误直接传递。
fn scan_block(
    bytes: &[u8],
    encoding: NewlineEncoding,
    start: usize,
    mut line_start: usize,
    mut visit: impl FnMut(LineIndexEntry) -> Result<bool>,
) -> Result<Option<usize>> {
    let end = (start + LINE_INDEX_BLOCK_BYTES).min(bytes.len());
    for candidate in memchr2_iter(b'\r', b'\n', &bytes[start..end]) {
        let Some((offset, next)) = encoding.line_break(bytes, start + candidate) else {
            continue;
        };
        // CRLF 的 LF 已由前一候选消费，包含 LF 恰好在下一个块开头的情况。
        if offset < line_start {
            continue;
        }
        if !visit(LineIndexEntry::from_offsets(line_start, offset)?)? {
            return Ok(None);
        }
        line_start = next;
    }
    // UTF-16 末尾如果只有孤立字节，仍应保留给解码器报告或替换。
    if end == bytes.len() && line_start < end {
        if !visit(LineIndexEntry::from_offsets(line_start, end)?)? {
            return Ok(None);
        }
        line_start = end;
    }
    Ok(Some(line_start))
}

/// 确保行读取范围没有出现整数溢出。
pub(crate) fn checked_line_span(start: LineIndexEntry, end: LineIndexEntry) -> Result<(u64, u64)> {
    let span_end = end
        .offset
        .checked_add(u64::from(end.byte_len))
        .ok_or_else(|| anyhow::anyhow!("日志行字节范围溢出"))?;
    let span_len = span_end
        .checked_sub(start.offset)
        .ok_or_else(|| anyhow::anyhow!("日志行字节范围无效"))?;
    if span_len > usize::MAX as u64 {
        bail!("可见日志范围过大，无法一次读取");
    }

    Ok((start.offset, span_len))
}

#[cfg(test)]
mod tests {
    use super::{
        CACHED_BLOCKS, LINE_INDEX_BLOCK_BYTES, LineIndex, LineIndexEntry,
        build_line_index_with_encoding_and_cancel, checked_line_span, for_each_line_span,
    };
    use crate::config::paths::isolated_test_file_path;
    use crate::log_io::mmap_backend::MappedLogFile;
    use anyhow::Result;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    /// 测试通过与分页文档相同的只读映射构建索引。
    fn build_line_index_with_encoding(path: &Path, label: &str) -> Result<LineIndex> {
        let mapped = Arc::new(MappedLogFile::open(path)?);
        build_line_index_with_encoding_and_cancel(mapped, label, &AtomicBool::new(false))
    }

    /// 省略编码的测试样本统一使用 UTF-8。
    fn build_line_index(path: &Path) -> Result<LineIndex> {
        build_line_index_with_encoding(path, "UTF-8")
    }

    /// 构造隔离测试文件路径，避免依赖真实项目文件。
    fn temp_path(name: &str) -> PathBuf {
        isolated_test_file_path("line-index", name)
    }

    /// 验证 LF、CRLF、CR 和末尾无换行都能得到正确字节范围。
    #[test]
    fn indexes_common_newline_styles() {
        let path = temp_path("mixed.log");
        fs::write(&path, b"a\nbb\r\nccc\rdddd").expect("应能写入测试日志");

        let index = build_line_index(&path).expect("应能建立行索引");

        assert_eq!(index.len(), 4);
        assert_eq!(index.get(0).unwrap().byte_len, 1);
        assert_eq!(index.get(1).unwrap().byte_len, 2);
        assert_eq!(index.get(2).unwrap().byte_len, 3);
        assert_eq!(index.get(3).unwrap().byte_len, 4);
        assert_eq!(index.longest_line_index(), 3);

        fs::remove_file(path).expect("应能清理测试日志");
    }

    /// 验证空文件不会产生虚假空行。
    #[test]
    fn empty_file_has_no_lines() {
        let path = temp_path("empty.log");
        fs::write(&path, []).expect("应能写入空文件");

        let index = build_line_index(&path).expect("应能建立空文件索引");

        assert!(index.is_empty());

        fs::remove_file(path).expect("应能清理测试日志");
    }

    /// 验证 Agent 取消后不会继续为大日志建立行索引。
    #[test]
    fn line_index_honors_cancel_flag_before_scanning() {
        let path = temp_path("cancelled.log");
        fs::write(&path, b"first\nsecond\n").expect("应能写入测试日志");
        let cancel_flag = AtomicBool::new(true);

        let mapped = Arc::new(MappedLogFile::open(&path).expect("应能映射测试日志"));
        let error = build_line_index_with_encoding_and_cancel(mapped, "UTF-8", &cancel_flag)
            .expect_err("取消后的索引任务必须停止");

        assert!(error.to_string().contains("已取消"));
        fs::remove_file(path).expect("应能清理测试日志");
    }

    /// 验证连续可见行范围可被合并为一个安全字节 span。
    #[test]
    fn checked_span_covers_multiple_lines() {
        let path = temp_path("span.log");
        fs::write(&path, b"alpha\nbeta\ngamma").expect("应能写入测试日志");
        let index = build_line_index(&path).expect("应能建立行索引");

        let (offset, len) =
            checked_line_span(index.get(0).unwrap(), index.get(2).unwrap()).unwrap();

        assert_eq!(offset, 0);
        assert_eq!(len, 16);

        fs::remove_file(path).expect("应能清理测试日志");
    }

    /// 验证 UTF-16LE 日志按双字节换行建立行索引，不会把单字节 0x0A/0x0D 错当边界。
    #[test]
    fn indexes_utf16le_newline_units() {
        let path = temp_path("utf16le.log");
        let mut bytes = vec![0xff, 0xfe];
        for unit in "a\n你\r\nb".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&path, bytes).expect("应能写入 UTF-16LE 日志");

        let index = build_line_index_with_encoding(&path, "UTF-16LE").expect("应能建立行索引");

        assert_eq!(index.len(), 3);
        assert_eq!(index.get(0).unwrap().offset, 0);
        assert_eq!(index.get(0).unwrap().byte_len, 4);
        assert_eq!(index.get(1).unwrap().offset, 6);
        assert_eq!(index.get(1).unwrap().byte_len, 2);
        assert_eq!(index.get(2).unwrap().offset, 12);
        assert_eq!(index.get(2).unwrap().byte_len, 2);

        fs::remove_file(path).expect("应能清理测试日志");
    }

    /// 检查稀疏索引和顺序扫描均能还原相同的行号与范围，回查顺序与建索引相反。
    fn assert_spans(bytes: &[u8], label: &str, expected: &[(usize, usize)]) {
        let path = temp_path("ranges.log");
        fs::write(&path, bytes).expect("应能写入范围样本");
        let index = build_line_index_with_encoding(&path, label).expect("应能建立行索引");
        assert_eq!(index.len(), expected.len());
        assert_eq!(index.get(expected.len()), None);
        let mut spans = Vec::new();
        for_each_line_span(
            &index.mapped,
            label,
            &AtomicBool::new(false),
            |number, entry| {
                assert_eq!(number, spans.len());
                spans.push(entry);
                Ok(true)
            },
        )
        .expect("应能完成顺序扫描");
        assert_eq!(spans.len(), expected.len());
        for (number, &(offset, len)) in expected.iter().enumerate().rev() {
            let entry = LineIndexEntry {
                offset: offset as u64,
                byte_len: len as u32,
            };
            assert_eq!(index.get(number), Some(entry));
            assert_eq!(spans[number], entry);
        }
        drop(index);
        fs::remove_file(path).expect("应能清理范围样本");
    }

    /// 长行穿过若干无换行块，随后 CR 与 LF 分处两块，最后一次换行不应补空行。
    #[test]
    fn restores_cross_block_lines_and_split_crlf() {
        let end = LINE_INDEX_BLOCK_BYTES * 4;
        let mut bytes = vec![b'x'; end - 1];
        bytes.extend_from_slice(b"\r\n\nZ\r");
        assert_spans(&bytes, "UTF-8", &[(0, end - 1), (end + 1, 0), (end + 2, 1)]);
        assert_spans(b"", "UTF-8", &[]);
        assert_spans(b"\r\n\r\r\n", "GB18030", &[(0, 0), (2, 0), (3, 0)]);
        assert_spans(&vec![b'A'; end], "UTF-8", &[(0, end)]);
    }

    /// UTF-16 两种端序都应识别跨块 CRLF，忽略非换行码元中的候选字节并保留孤立尾字节。
    #[test]
    fn utf16_split_crlf_preserves_non_break_units_and_partial_tail() {
        let end = LINE_INDEX_BLOCK_BYTES;
        for label in ["UTF-16LE", "UTF-16BE"] {
            let mut bytes = vec![0; end - 2];
            for unit in [13u16, 10, 0x0a00, 0x000d, 0x0d0a, 10] {
                let pair = if label == "UTF-16LE" {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                };
                bytes.extend_from_slice(&pair);
            }
            bytes.push(b'\n');
            assert_spans(
                &bytes,
                label,
                &[(0, end - 2), (end + 2, 2), (end + 6, 2), (end + 10, 1)],
            );
        }
    }

    /// 逐字节换行的文件不能按行数常驻偏移；并发读者访问旧块时只允许重新生成有限块。
    #[test]
    fn dense_newlines_keep_a_bounded_shared_cache() {
        let path = temp_path("dense.log");
        let blocks = CACHED_BLOCKS + 2;
        let len = LINE_INDEX_BLOCK_BYTES * blocks;
        fs::write(&path, vec![b'\n'; len]).expect("应能写入密集换行样本");
        let index = build_line_index(&path).expect("应能建立密集换行索引");
        assert_eq!(index.blocks.len(), blocks);
        assert_eq!(index.len(), len);
        assert_eq!(index.longest_line_byte_len(), 0);
        assert!(index.cache.lock().unwrap().is_empty());
        std::thread::scope(|scope| {
            for worker in 0..2 {
                let shared = index.clone();
                scope.spawn(move || {
                    for block in 0..blocks {
                        let number = (block + worker) % blocks * LINE_INDEX_BLOCK_BYTES;
                        assert_eq!(shared.get(number).unwrap().offset, number as u64);
                        assert_eq!(shared.get(number + 1).unwrap().byte_len, 0);
                    }
                });
            }
        });
        assert_eq!(index.get(0).unwrap().offset, 0);
        assert_eq!(index.cache.lock().unwrap().len(), CACHED_BLOCKS);
        drop(index);
        fs::remove_file(path).expect("应能清理密集换行样本");
    }

    /// 回调主动结束、回调失败与任务取消必须是三种可区分的结果。
    #[test]
    fn sequential_visit_distinguishes_stop_failure_and_cancellation() {
        let path = temp_path("sequential.log");
        fs::write(&path, b"one\ntwo\n").expect("应能写入顺序扫描样本");
        let mapped = MappedLogFile::open(&path).expect("应能映射顺序扫描样本");
        let running = AtomicBool::new(false);
        let mut count = 0;
        for_each_line_span(&mapped, "UTF-8", &running, |_, _| {
            count += 1;
            Ok(false)
        })
        .expect("应允许访问者提前结束");
        assert_eq!(count, 1);
        let error = for_each_line_span(&mapped, "UTF-8", &running, |_, _| {
            anyhow::bail!("访问者读取失败")
        })
        .expect_err("访问失败必须向上传递");
        assert_eq!(error.to_string(), "访问者读取失败");
        let error = for_each_line_span(&mapped, "UTF-8", &AtomicBool::new(true), |_, _| {
            panic!("取消后不能继续回调")
        })
        .expect_err("取消必须向上传递");
        assert!(error.to_string().contains("已取消"));
        drop(mapped);
        fs::remove_file(path).expect("应能清理顺序扫描样本");
    }

    /// 行长上限应在构建期明确拒绝，不能缩窄后向读取器交付错误范围。
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn oversized_line_is_rejected_before_truncation() {
        assert!(LineIndexEntry::from_offsets(0, u32::MAX as usize).is_ok());
        assert!(LineIndexEntry::from_offsets(0, u32::MAX as usize + 1).is_err());
    }
}
