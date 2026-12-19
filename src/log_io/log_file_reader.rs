//! 文件职责：实现日志文件统一读取器和分页文档模型。
//! 创建日期：2026-06-09
//! 修改日期：2026-07-16
//! 作者：Argus 开发团队
//! 主要功能：根据日志大小选择内存行文档或分页文档，避免超大日志被整体解码成单个字符串。

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, bail};

use super::line_window::{LineWindow, decode_line_window};
use super::preview::LogPreview;
use crate::loader::SourceLocation;
use crate::log_io::encoding_detector::{
    DecodedText, decode_log_bytes, decode_log_bytes_with_known_encoding, sample_encoding,
};
use crate::log_io::line_index::{
    LineIndex, LineIndexEntry, build_line_index_with_encoding_and_cancel, checked_line_span,
    for_each_line_span,
};
use crate::log_io::mmap_backend::MappedLogFile;

/// 超大日志分页阈值；超过该大小后不再整体解码到内存。
pub(crate) const LARGE_LOG_THRESHOLD_BYTES: u64 = 30 * 1024 * 1024;
/// 分页行缓存上限，避免大日志滚动后把已访问内容全部留在内存中。
const PAGED_DECODE_CACHE_LIMIT_BYTES: usize = 64 * 1024 * 1024;
/// 哈希表预留空间、行记录、Arc 头和淘汰队列的保守固定开销，空行也必须占用预算。
const PAGED_CACHE_ENTRY_OVERHEAD_BYTES: usize =
    2 * std::mem::size_of::<(usize, PagedLine)>() + 3 * std::mem::size_of::<usize>();
/// 分页搜索批量读取字节上限；顺序扫描时按字节窗口合并行，避免逐行 seek/read。
const PAGED_SEARCH_BATCH_BYTES: u64 = 8 * 1024 * 1024;

/// 打开日志的请求模型，隔离 UI 状态和底层读取实现。
#[derive(Clone, Debug)]
pub(crate) struct OpenLogRequest {
    /// 来源位置，读取前由来源提供完整工作副本。
    pub location: SourceLocation,
    /// UI 展示名称。
    pub label: String,
    /// 用户设置的默认编码名称。
    pub default_encoding: String,
}

/// 日志读取生命周期状态，存入应用状态供内容区和状态栏展示。
#[derive(Debug)]
pub(crate) enum LogOpenState {
    /// 尚未开始读取。
    Idle,
    /// 后台任务正在打开或索引日志。
    Loading {
        /// 读取提示，用于状态栏展示。
        message: String,
        preview: Option<LogPreview>,
        _task: ReaderTask,
    },
    /// 日志已完成首轮读取并可显示文本。
    Ready(LogReaderHandle),
    /// 打开或读取失败。
    Failed {
        /// 错误详情。
        message: String,
    },
}

/// 任务所有者随读取状态一起释放，关闭标签、替换来源时中止后台扫描。
#[derive(Default, Debug)]
pub(crate) struct ReaderTask(pub(crate) Arc<AtomicBool>);

impl Drop for ReaderTask {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// 打开后的日志读取句柄，保存统一文档模型并提供状态栏统计。
#[derive(Clone, Debug)]
pub(crate) struct LogReaderHandle {
    /// UI 展示名称。
    pub label: String,
    /// 来源路径展示文本。
    pub path: String,
    /// 当前日志文档。
    document: LogDocument,
}

impl LogReaderHandle {
    /// 返回当前日志文档。
    pub(crate) fn document(&self) -> &LogDocument {
        &self.document
    }

    /// 返回内存文档的完整行列表；分页文档返回 `None`。
    pub(crate) fn in_memory_lines(&self) -> Option<Arc<Vec<String>>> {
        match &self.document {
            LogDocument::InMemory(document) => Some(document.lines.clone()),
            LogDocument::Paged(_) => None,
        }
    }

    /// 返回总行数。
    pub(crate) fn line_count(&self) -> usize {
        self.document.line_count()
    }

    /// 返回日志文本是否为空。
    pub(crate) fn is_empty(&self) -> bool {
        self.document.line_count() == 0
    }

    /// 读取指定范围内的日志行文本，供复制和 UI 可见区渲染复用。
    pub(crate) fn lines(
        &self,
        start_line: usize,
        max_lines: usize,
    ) -> Result<Vec<DisplayedLogLine>> {
        self.document.lines(start_line, max_lines)
    }

    /// 返回用于横向滚动估算的最长显示列数，不在分页文档中读取正文。
    pub(crate) fn estimated_longest_display_columns(&self) -> usize {
        self.document.estimated_longest_display_columns()
    }
}

/// UI 可展示的日志文档；小文件在内存中，大文件按页读取。
#[derive(Clone, Debug)]
pub(crate) enum LogDocument {
    /// 小日志完整拆行为内存行列表。
    InMemory(InMemoryLogDocument),
    /// 大日志只保存行索引，正文按需读取。
    Paged(PagedLogDocument),
}

impl LogDocument {
    /// 返回日志行数。
    pub(crate) fn line_count(&self) -> usize {
        match self {
            Self::InMemory(document) => document.line_count(),
            Self::Paged(document) => document.line_count(),
        }
    }

    /// 按范围读取日志行。
    pub(crate) fn lines(
        &self,
        start_line: usize,
        max_lines: usize,
    ) -> Result<Vec<DisplayedLogLine>> {
        match self {
            Self::InMemory(document) => Ok(document
                .lines
                .iter()
                .enumerate()
                .skip(start_line)
                .take(max_lines)
                .map(|(line_number, text)| DisplayedLogLine {
                    line_number,
                    text: text.clone(),
                })
                .collect()),
            Self::Paged(document) => {
                document
                    .read_visible_lines(start_line, max_lines)
                    .map(|lines| {
                        lines
                            .into_iter()
                            .map(|line| DisplayedLogLine {
                                line_number: line.line_number,
                                text: line.text.to_string(),
                            })
                            .collect()
                    })
            }
        }
    }

    /// 返回最长显示列数估算；分页文档只使用索引元信息，避免 UI 渲染路径读取正文。
    pub(crate) fn estimated_longest_display_columns(&self) -> usize {
        match self {
            Self::InMemory(document) => document.longest_display_columns,
            Self::Paged(document) => document.estimated_longest_display_columns(),
        }
    }
}

/// 小日志内存文档。
#[derive(Clone, Debug)]
pub(crate) struct InMemoryLogDocument {
    /// 已解码行列表，不包含行尾换行符。
    pub lines: Arc<Vec<String>>,
    /// 最长展示列数，读取阶段预计算，避免 UI 切换页签时重新扫描长行。
    pub longest_display_columns: usize,
}

impl InMemoryLogDocument {
    /// 返回日志行数。
    pub(crate) fn line_count(&self) -> usize {
        self.lines.len()
    }
}

/// 分页读取后返回的一行日志。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PagedLine {
    /// 0 基行号。
    pub line_number: usize,
    /// 已解码正文，不包含行尾换行符。
    pub text: Arc<str>,
    /// 原始字节偏移。
    pub byte_offset: u64,
}

/// UI 展示用日志行。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DisplayedLogLine {
    /// 0 基行号。
    pub line_number: usize,
    /// 行正文。
    pub text: String,
}

/// 大日志分页文档。
#[derive(Clone, Debug)]
pub(crate) struct PagedLogDocument {
    /// 可 seek 的本地文件路径；工作目录物化后统一为普通日志文件。
    path: PathBuf,
    /// 实际采用的编码标签。
    encoding: String,
    /// 运行期逐行自修复得到的编码；用于样本误判后避免每一行重复自动检测。
    encoding_override: Arc<Mutex<Option<String>>>,
    /// 用户配置的兜底编码，用于逐行解码。
    preferred_encoding: String,
    /// 行号到字节范围索引。
    line_index: LineIndex,
    /// 解码行缓存。
    cache: Arc<Mutex<PagedLineCache>>,
    /// 只读内存映射；按行读取直接切片，不再为每次滚动执行 seek/read 系统调用。
    ///
    /// 用 `Arc` 共享：克隆分页文档只复制句柄，不重复建立映射。
    mapped: Arc<MappedLogFile>,
}

impl PagedLogDocument {
    /// 从可 seek 本地路径创建分页文档。
    ///
    /// 参数说明：
    /// - `path`：本地普通日志文件路径。
    /// - `preferred_encoding`：用户配置的兜底编码。
    ///
    /// 返回值：可按行分页读取的文档。
    #[cfg(test)]
    pub(crate) fn open(path: PathBuf, preferred_encoding: String) -> Result<Self> {
        Self::from_mapping(
            path.clone(),
            Arc::new(MappedLogFile::open(&path)?),
            preferred_encoding,
            &AtomicBool::new(false),
        )
    }

    /// 由同一映射完成编码检测、索引和后续分页，避免打开两次文件。
    fn from_mapping(
        path: PathBuf,
        mapped: Arc<MappedLogFile>,
        preferred_encoding: String,
        cancel_flag: &AtomicBool,
    ) -> Result<Self> {
        let encoding = sample_encoding(mapped.as_slice(), &preferred_encoding);
        let line_index =
            build_line_index_with_encoding_and_cancel(mapped.clone(), &encoding, cancel_flag)?;
        Ok(Self {
            path,
            encoding,
            encoding_override: Arc::new(Mutex::new(None)),
            preferred_encoding,
            line_index,
            cache: Arc::new(Mutex::new(PagedLineCache::new(
                PAGED_DECODE_CACHE_LIMIT_BYTES,
            ))),
            mapped,
        })
    }

    /// 返回日志行数。
    pub(crate) fn line_count(&self) -> usize {
        self.line_index.len()
    }

    /// 返回最长显示列数估算，不读取最长行正文。
    pub(crate) fn estimated_longest_display_columns(&self) -> usize {
        let byte_len = self.line_index.longest_line_byte_len() as usize;
        let encoding = self.effective_encoding_label();
        if encoding.eq_ignore_ascii_case("UTF-16LE") || encoding.eq_ignore_ascii_case("UTF-16BE") {
            byte_len / 2
        } else {
            byte_len
        }
    }

    /// 读取单行日志。
    pub(crate) fn read_line(&self, line_number: usize) -> Result<Option<PagedLine>> {
        self.read_visible_lines(line_number, 1)
            .map(|mut lines| lines.pop())
    }

    /// 批量读取连续可见行，缓存命中时不访问文件。
    ///
    /// 参数说明：
    /// - `start_line`：起始 0 基行号。
    /// - `max_lines`：最大读取行数，通常为当前视口容量。
    ///
    /// 返回值：按行号升序排列的解码行。
    pub(crate) fn read_visible_lines(
        &self,
        start_line: usize,
        max_lines: usize,
    ) -> Result<Vec<PagedLine>> {
        if max_lines == 0 || start_line >= self.line_index.len() {
            return Ok(Vec::new());
        }

        let end_line = start_line
            .saturating_add(max_lines)
            .min(self.line_index.len());
        let mut ordered = Vec::with_capacity(end_line - start_line);
        let mut missing = Vec::new();

        if let Ok(cache) = self.cache.lock() {
            for line_number in start_line..end_line {
                if let Some(line) = cache.get(line_number) {
                    ordered.push(Some(line));
                } else {
                    ordered.push(None);
                    missing.push(line_number);
                }
            }
        } else {
            for line_number in start_line..end_line {
                ordered.push(None);
                missing.push(line_number);
            }
        }

        if !missing.is_empty() {
            let decoded = self.read_missing_lines(&missing)?;
            if let Ok(mut cache) = self.cache.lock() {
                for line in &decoded {
                    cache.insert(line.clone());
                }
            }

            let mut decoded_iter = decoded.into_iter();
            for slot in &mut ordered {
                if slot.is_none() {
                    *slot = decoded_iter.next();
                }
            }
        }

        Ok(ordered.into_iter().flatten().collect())
    }

    /// 仅在后台准备可见区。超长行不放入整行缓存，避免单行超过预算后被反复解码和淘汰。
    pub(crate) fn viewport(
        &self,
        rows: Range<usize>,
        columns: Range<usize>,
    ) -> Result<Vec<LineWindow>> {
        const MAX_CACHED_LINE_BYTES: u32 = 64 * 1024;
        rows.map(|number| {
            let entry = self.line_index.get(number).context("分页预取行号越界")?;
            if entry.byte_len > MAX_CACHED_LINE_BYTES {
                let bytes = self.read_byte_span(entry.offset, u64::from(entry.byte_len))?;
                decode_line_window(bytes, &self.effective_encoding_label(), columns.clone())
            } else {
                let line = self.read_line(number)?.context("分页预取行已失效")?;
                Ok(LineWindow {
                    text: line.text.to_string(),
                    start_column: 0,
                    start_byte: 0,
                })
            }
        })
        .collect()
    }

    /// 按行号升序遍历分页日志行，读取时按连续字节窗口合并 I/O。
    ///
    /// 参数说明：
    /// - `line_range`：需要遍历的 0 基行号范围，超出文档行数会自动裁剪。
    /// - `callback`：每解码一行调用；返回 `false` 表示调用方已找到目标，可以提前停止。
    ///
    /// 返回值：`true` 表示完整遍历，`false` 表示被回调提前停止。
    pub(crate) fn for_each_line_in_range<F>(
        &self,
        line_range: Range<usize>,
        mut callback: F,
    ) -> Result<bool>
    where
        F: FnMut(DisplayedLogLine) -> bool,
    {
        let range_end = line_range.end.min(self.line_index.len());
        let mut current_line = line_range.start.min(range_end);

        while current_line < range_end {
            let Some((batch_start, batch_end, batch_offset, batch_len)) =
                self.next_forward_scan_batch(current_line, range_end)?
            else {
                return Ok(true);
            };
            let span = self.read_byte_span(batch_offset, batch_len)?;

            for line_number in batch_start..batch_end {
                let Some(line) =
                    self.decode_displayed_line_from_batch(line_number, batch_offset, span)?
                else {
                    continue;
                };
                if !callback(line) {
                    return Ok(false);
                }
            }

            current_line = batch_end;
        }

        Ok(true)
    }

    /// 按行号降序遍历分页日志行，服务“上一个”这类反向定位场景。
    ///
    /// 参数说明：
    /// - `line_range`：需要遍历的 0 基行号范围，超出文档行数会自动裁剪。
    /// - `callback`：每解码一行调用；返回 `false` 表示调用方已找到目标，可以提前停止。
    ///
    /// 返回值：`true` 表示完整遍历，`false` 表示被回调提前停止。
    pub(crate) fn for_each_line_in_range_rev<F>(
        &self,
        line_range: Range<usize>,
        mut callback: F,
    ) -> Result<bool>
    where
        F: FnMut(DisplayedLogLine) -> bool,
    {
        let range_start = line_range.start.min(self.line_index.len());
        let mut current_end = line_range.end.min(self.line_index.len());

        while current_end > range_start {
            let Some((batch_start, batch_end, batch_offset, batch_len)) =
                self.next_reverse_scan_batch(range_start, current_end)?
            else {
                return Ok(true);
            };
            let span = self.read_byte_span(batch_offset, batch_len)?;

            for line_number in (batch_start..batch_end).rev() {
                let Some(line) =
                    self.decode_displayed_line_from_batch(line_number, batch_offset, span)?
                else {
                    continue;
                };
                if !callback(line) {
                    return Ok(false);
                }
            }

            current_end = batch_start;
        }

        Ok(true)
    }

    /// 读取未命中的连续可见范围，并逐行解码。
    fn read_missing_lines(&self, missing: &[usize]) -> Result<Vec<PagedLine>> {
        let first_line = missing[0];
        let last_line = *missing
            .last()
            .ok_or_else(|| anyhow::anyhow!("分页日志缺失行范围为空"))?;
        let first_entry = self
            .line_index
            .get(first_line)
            .ok_or_else(|| anyhow::anyhow!("日志行 {} 不存在", first_line + 1))?;
        let last_entry = self
            .line_index
            .get(last_line)
            .ok_or_else(|| anyhow::anyhow!("日志行 {} 不存在", last_line + 1))?;
        let (span_offset, span_len) = checked_line_span(first_entry, last_entry)?;
        let span = self.read_byte_span(span_offset, span_len)?;
        let mut decoded = Vec::with_capacity(missing.len());

        for line_number in missing {
            let entry = self
                .line_index
                .get(*line_number)
                .ok_or_else(|| anyhow::anyhow!("日志行 {} 不存在", line_number + 1))?;
            decoded.push(self.decode_line_from_span(*line_number, entry, first_entry, span)?);
        }

        Ok(decoded)
    }

    /// 从只读映射中切出指定原始字节范围。
    ///
    /// 返回值：借用映射内存的切片；映射建立后不再产生系统调用与整段字节副本。
    fn read_byte_span(&self, offset: u64, len: u64) -> Result<&[u8]> {
        self.mapped
            .byte_span(offset, len)
            .with_context(|| format!("无法读取分页日志：{}", self.path.display()))
    }

    /// 从合并读取的 span 中切出单行并解码。
    fn decode_line_from_span(
        &self,
        line_number: usize,
        entry: LineIndexEntry,
        first_entry: LineIndexEntry,
        span: &[u8],
    ) -> Result<PagedLine> {
        let relative_offset = entry
            .offset
            .checked_sub(first_entry.offset)
            .ok_or_else(|| anyhow::anyhow!("分页日志行偏移无效"))?;
        let start = usize::try_from(relative_offset)
            .map_err(|_| anyhow::anyhow!("分页日志行偏移过大，无法读取"))?;
        let end = start
            .checked_add(entry.byte_len as usize)
            .ok_or_else(|| anyhow::anyhow!("分页日志行长度溢出"))?;
        let bytes = span
            .get(start..end)
            .ok_or_else(|| anyhow::anyhow!("分页日志行范围超出读取结果"))?;
        let decoded = self.decode_line_bytes(bytes);

        Ok(PagedLine {
            line_number,
            text: Arc::from(decoded.text),
            byte_offset: entry.offset,
        })
    }

    /// 计算正向搜索的下一批连续字节窗口。
    fn next_forward_scan_batch(
        &self,
        current_line: usize,
        range_end: usize,
    ) -> Result<Option<(usize, usize, u64, u64)>> {
        let Some(first_entry) = self.line_index.get(current_line) else {
            return Ok(None);
        };
        let batch_start = current_line;
        let mut batch_end = current_line + 1;
        let batch_offset = first_entry.offset;
        let mut batch_len = u64::from(first_entry.byte_len);

        while batch_end < range_end {
            let Some(next_entry) = self.line_index.get(batch_end) else {
                break;
            };
            let next_end = next_entry
                .offset
                .checked_add(u64::from(next_entry.byte_len))
                .ok_or_else(|| anyhow::anyhow!("分页日志搜索批次范围溢出"))?;
            let candidate_len = next_end
                .checked_sub(batch_offset)
                .ok_or_else(|| anyhow::anyhow!("分页日志搜索批次范围无效"))?;
            if candidate_len > PAGED_SEARCH_BATCH_BYTES && batch_end > batch_start + 1 {
                break;
            }
            batch_len = candidate_len;
            batch_end += 1;
            if candidate_len >= PAGED_SEARCH_BATCH_BYTES {
                break;
            }
        }

        Ok(Some((batch_start, batch_end, batch_offset, batch_len)))
    }

    /// 计算反向搜索的下一批连续字节窗口。
    fn next_reverse_scan_batch(
        &self,
        range_start: usize,
        current_end: usize,
    ) -> Result<Option<(usize, usize, u64, u64)>> {
        if current_end <= range_start {
            return Ok(None);
        }

        let last_line = current_end - 1;
        let Some(last_entry) = self.line_index.get(last_line) else {
            return Ok(None);
        };
        let batch_end = current_end;
        let mut batch_start = last_line;
        let last_byte_end = last_entry
            .offset
            .checked_add(u64::from(last_entry.byte_len))
            .ok_or_else(|| anyhow::anyhow!("分页日志搜索批次范围溢出"))?;
        let mut batch_offset = last_entry.offset;
        let mut batch_len = u64::from(last_entry.byte_len);

        while batch_start > range_start {
            let previous_line = batch_start - 1;
            let Some(previous_entry) = self.line_index.get(previous_line) else {
                break;
            };
            let candidate_len = last_byte_end
                .checked_sub(previous_entry.offset)
                .ok_or_else(|| anyhow::anyhow!("分页日志搜索批次范围无效"))?;
            if candidate_len > PAGED_SEARCH_BATCH_BYTES && batch_start + 1 < batch_end {
                break;
            }
            batch_start = previous_line;
            batch_offset = previous_entry.offset;
            batch_len = candidate_len;
            if candidate_len >= PAGED_SEARCH_BATCH_BYTES {
                break;
            }
        }

        Ok(Some((batch_start, batch_end, batch_offset, batch_len)))
    }

    /// 从搜索批次字节中切出并解码一行展示文本。
    fn decode_displayed_line_from_batch(
        &self,
        line_number: usize,
        batch_offset: u64,
        span: &[u8],
    ) -> Result<Option<DisplayedLogLine>> {
        let Some(entry) = self.line_index.get(line_number) else {
            return Ok(None);
        };
        let relative_offset = entry
            .offset
            .checked_sub(batch_offset)
            .ok_or_else(|| anyhow::anyhow!("分页日志搜索行偏移无效"))?;
        let start = usize::try_from(relative_offset)
            .map_err(|_| anyhow::anyhow!("分页日志搜索行偏移过大"))?;
        let end = start
            .checked_add(entry.byte_len as usize)
            .ok_or_else(|| anyhow::anyhow!("分页日志搜索行长度溢出"))?;
        let bytes = span
            .get(start..end)
            .ok_or_else(|| anyhow::anyhow!("分页日志搜索行范围超出读取结果"))?;
        let decoded = self.decode_line_bytes(bytes);

        Ok(Some(DisplayedLogLine {
            line_number,
            text: decoded.text,
        }))
    }

    /// 返回当前分页文档应使用的编码标签；运行期修复优先于初始样本结果。
    fn effective_encoding_label(&self) -> String {
        self.encoding_override
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| self.encoding.clone())
    }

    /// 解码单行字节，并在发现更可靠编码时更新分页文档运行期编码缓存。
    fn decode_line_bytes(&self, bytes: &[u8]) -> DecodedText {
        let previous_encoding = self.effective_encoding_label();
        let decoded = decode_log_bytes_with_known_encoding(
            bytes,
            &previous_encoding,
            &self.preferred_encoding,
        );
        if !decoded
            .encoding_label
            .eq_ignore_ascii_case(previous_encoding.as_str())
        {
            self.promote_runtime_encoding(decoded.encoding_label.as_str());
        }
        decoded
    }

    /// 记录逐行解码自修复出的编码，并清空旧编码下的缓存行。
    fn promote_runtime_encoding(&self, encoding_label: &str) {
        let mut changed = false;
        if let Ok(mut guard) = self.encoding_override.lock() {
            let current = guard.as_deref().unwrap_or(self.encoding.as_str());
            if !encoding_label.eq_ignore_ascii_case(current) {
                *guard = Some(encoding_label.to_string());
                changed = true;
            }
        }

        if changed {
            // 旧缓存可能包含误判编码下的乱码行；切换运行期编码后必须丢弃。
            if let Ok(mut cache) = self.cache.lock() {
                cache.clear();
            }
        }
    }
}

/// 简单行缓存；按插入顺序淘汰，避免在 UI 渲染热路径中为每次命中重排缓存。
#[derive(Debug)]
struct PagedLineCache {
    /// 最大缓存字节数。
    limit_bytes: usize,
    /// 当前缓存估算字节数。
    used_bytes: usize,
    /// 行号到已解码行。
    lines: HashMap<usize, PagedLine>,
    /// 插入顺序，队首为最早进入缓存的行。
    order: VecDeque<usize>,
}

impl PagedLineCache {
    /// 创建缓存。
    fn new(limit_bytes: usize) -> Self {
        Self {
            limit_bytes,
            used_bytes: 0,
            lines: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// 命中只做哈希查询，按插入顺序淘汰，避免 UI 每读一行都遍历完整缓存。
    fn get(&self, line_number: usize) -> Option<PagedLine> {
        self.lines.get(&line_number).cloned()
    }

    /// 插入缓存行，并按总字节数淘汰旧行。
    fn insert(&mut self, line: PagedLine) {
        let line_number = line.line_number;
        if let Some(old) = self.lines.insert(line_number, line) {
            self.used_bytes = self.used_bytes.saturating_sub(Self::entry_bytes(&old));
            if let Some(current) = self.lines.get(&line_number) {
                self.used_bytes = self.used_bytes.saturating_add(Self::entry_bytes(current));
            }
            self.evict_if_needed();
            return;
        }

        if let Some(current) = self.lines.get(&line_number) {
            self.used_bytes = self.used_bytes.saturating_add(Self::entry_bytes(current));
        }
        self.order.push_back(line_number);
        self.evict_if_needed();
    }

    /// 清空所有缓存行；用于分页文档运行期编码被修复后丢弃旧解码结果。
    fn clear(&mut self) {
        self.used_bytes = 0;
        self.lines.clear();
        self.order.clear();
    }

    /// 正文与固定结构共同计费，防止大量短行绕过缓存上限。
    fn entry_bytes(line: &PagedLine) -> usize {
        line.text
            .len()
            .saturating_add(PAGED_CACHE_ENTRY_OVERHEAD_BYTES)
    }

    /// 淘汰最早插入的行，命中查询不改变队列顺序。
    fn evict_if_needed(&mut self) {
        while self.used_bytes > self.limit_bytes {
            let Some(line_number) = self.order.pop_front() else {
                break;
            };
            let Some(line) = self.lines.remove(&line_number) else {
                continue;
            };
            self.used_bytes = self.used_bytes.saturating_sub(Self::entry_bytes(&line));
        }
    }
}

/// 日志文件读取器入口；所有后端选择逻辑集中在这里，UI 不直接 match 来源类型。
#[derive(Debug, Default)]
pub(crate) struct LogFileReader;

impl LogFileReader {
    /// 打开指定来源并返回可按行显示的日志句柄。
    ///
    /// 参数说明：
    /// - `request`：包含来源 ID、位置、标签和默认编码。
    ///
    /// 返回值：读取成功的句柄；失败时带上下文错误。
    #[cfg(test)]
    pub(crate) fn open(request: OpenLogRequest) -> Result<LogReaderHandle> {
        Self::open_with_preview(request, &AtomicBool::new(false), None)
    }

    /// 日志正文只使用准备完成的工作副本。可选预览在全量解码或行索引之前交给前台。
    pub(crate) fn open_with_preview(
        request: OpenLogRequest,
        cancelled: &AtomicBool,
        preview: Option<async_channel::Sender<LogPreview>>,
    ) -> Result<LogReaderHandle> {
        let wants_preview = preview.is_some();
        let mut sender = preview;
        let mut publish = |bytes: &[u8]| -> Result<()> {
            if let Some(sender) = sender.take() {
                let prefix =
                    LogPreview::new(request.label.clone(), bytes, &request.default_encoding);
                sender
                    .try_send(prefix)
                    .map_err(|_| anyhow::anyhow!("日志预览已取消"))?;
            }
            Ok(())
        };
        let mapped = if wants_preview {
            open_mapping(&request, cancelled, Some(&mut publish))?
        } else {
            open_mapping(&request, cancelled, None)?
        };
        let byte_len = mapped.len() as u64;
        if byte_len > crate::loader::workspace::PREVIEW_THRESHOLD_BYTES {
            publish(mapped.as_slice())?;
        }
        if cancelled.load(Ordering::Relaxed) {
            bail!("日志读取已取消");
        }
        if byte_len <= LARGE_LOG_THRESHOLD_BYTES {
            return build_memory_handle(request, mapped.as_slice());
        }
        let path = request.location.path().to_owned();
        let document = LogDocument::Paged(PagedLogDocument::from_mapping(
            path,
            Arc::new(mapped),
            request.default_encoding,
            cancelled,
        )?);
        Ok(LogReaderHandle {
            label: request.label,
            path: request.location.display_path(),
            document,
        })
    }

    /// 全文扫描只按序访问一次。小文件沿用完整解码，大文件逐行回调且结束前不猜测总行数。
    /// 返回文件大小和已访问行数，回调返回 false 时提前结束，读取或取消错误继续上抛。
    pub(crate) fn scan_with_cancel_flag(
        request: OpenLogRequest,
        cancel_flag: Arc<AtomicBool>,
        mut on_line: impl FnMut(DisplayedLogLine, Option<usize>) -> bool,
    ) -> Result<(u64, usize)> {
        let mapped = open_mapping(&request, &cancel_flag, None)?;
        let byte_len = mapped.len() as u64;
        let mut visited = 0;
        if byte_len <= LARGE_LOG_THRESHOLD_BYTES {
            let decoded = decode_log_bytes(mapped.as_slice(), &request.default_encoding);
            let lines = split_decoded_lines(&decoded.text);
            let count = lines.len();
            for (line_number, text) in lines.into_iter().enumerate() {
                if cancel_flag.load(Ordering::Relaxed) {
                    bail!("日志读取已取消");
                }
                visited += 1;
                if !on_line(DisplayedLogLine { line_number, text }, Some(count)) {
                    break;
                }
            }
        } else {
            let initial = sample_encoding(mapped.as_slice(), &request.default_encoding);
            let mut encoding = initial.clone();
            for_each_line_span(&mapped, &initial, &cancel_flag, |line_number, entry| {
                let bytes = mapped.byte_span(entry.offset, u64::from(entry.byte_len))?;
                let decoded = decode_log_bytes_with_known_encoding(
                    bytes,
                    &encoding,
                    &request.default_encoding,
                );
                encoding = decoded.encoding_label;
                visited += 1;
                Ok(on_line(
                    DisplayedLogLine {
                        line_number,
                        text: decoded.text,
                    },
                    None,
                ))
            })?;
        }
        Ok((byte_len, visited))
    }
}

/// 搜索和阅读都在工作目录内打开经过校验的文件，避免以写入中的文件建立映射。
fn open_mapping(
    request: &OpenLogRequest,
    cancelled: &AtomicBool,
    preview: Option<&mut crate::loader::log_source::PrefixCallback<'_>>,
) -> Result<MappedLogFile> {
    let stopped = || cancelled.load(Ordering::Relaxed);
    let path = request.location.prepare_with_preview(&stopped, preview)?;
    MappedLogFile::open(path)
}

/// 从完整字节构建内存行文档。
fn build_memory_handle(request: OpenLogRequest, bytes: &[u8]) -> Result<LogReaderHandle> {
    let decoded = decode_log_bytes(bytes, &request.default_encoding);
    let lines = split_decoded_lines(&decoded.text);
    let longest_line_index = longest_line_index(&lines);
    let longest_display_columns = lines
        .get(longest_line_index)
        .map(|line| display_column_count(line))
        .unwrap_or_default();
    let document = LogDocument::InMemory(InMemoryLogDocument {
        lines: Arc::new(lines),
        longest_display_columns,
    });

    Ok(LogReaderHandle {
        label: request.label,
        path: request.location.display_path(),
        document,
    })
}

/// 将解码后的完整文本拆为行，不把末尾换行额外显示为空行。
fn split_decoded_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let mut start = 0_usize;
    let bytes = text.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\n' => {
                lines.push(text[start..index].to_string());
                index += 1;
                start = index;
            }
            b'\r' => {
                lines.push(text[start..index].to_string());
                index += 1;
                if bytes.get(index) == Some(&b'\n') {
                    index += 1;
                }
                start = index;
            }
            _ => index += 1,
        }
    }
    if start < text.len() {
        lines.push(text[start..].to_string());
    }

    lines
}

/// 返回最长行索引。
fn longest_line_index(lines: &[String]) -> usize {
    lines
        .iter()
        .enumerate()
        .max_by_key(|(_, line)| line.len())
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// 返回展示列估算；制表符按日志阅读区规则扩展为 4 列。
fn display_column_count(line: &str) -> usize {
    line.chars()
        .map(|character| if character == '\t' { 4 } else { 1 })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::{PAGED_CACHE_ENTRY_OVERHEAD_BYTES, PagedLine, PagedLineCache};
    use std::sync::Arc;

    /// 一行超过整份缓存预算时仍能切换可见列，预览只交付一次，整行不会进入缓存。
    #[test]
    fn preview_and_viewport_handle_a_line_larger_than_the_cache() {
        use super::{LogDocument, LogFileReader, OpenLogRequest, SourceLocation};
        use std::io::Write;
        use std::sync::atomic::AtomicBool;

        let dir = crate::config::paths::temporary_test_dir("wide-log-preview");
        let path = dir.path().join("wide.log");
        let chunk = vec![b'x'; 1024 * 1024];
        let mut file = std::fs::File::create(&path).unwrap();
        for _ in 0..=super::PAGED_DECODE_CACHE_LIMIT_BYTES / chunk.len() {
            file.write_all(&chunk).unwrap();
        }
        file.write_all(b"\r\nsecond").unwrap();
        drop(file);
        let request = OpenLogRequest {
            location: SourceLocation::LocalPath(path),
            label: "wide.log".into(),
            default_encoding: "UTF-8".into(),
        };
        let (sender, receiver) = async_channel::bounded(1);
        let handle = LogFileReader::open_with_preview(
            request.clone(),
            &AtomicBool::new(false),
            Some(sender),
        )
        .unwrap();
        let preview = receiver.try_recv().unwrap();
        assert_eq!(preview.rows.len(), 1);
        assert_eq!(preview.rows[0], "x".repeat(2048));
        assert!(receiver.is_closed());
        let LogDocument::Paged(document) = handle.document() else {
            panic!("超长日志应使用分页阅读");
        };
        assert_eq!(document.line_count(), 2);
        let first = document.viewport(0..2, 0..40).unwrap();
        assert_eq!(first[0].text, "x".repeat(40));
        assert_eq!(first[1].text, "second");
        let next = document.viewport(0..1, 100_000..100_040).unwrap();
        assert_eq!(next[0].text, first[0].text);
        assert_eq!(next[0].start_byte, 100_000);
        assert!(document.cache.lock().unwrap().get(0).is_none());
        assert!(document.viewport(2..3, 0..40).is_err());
        let (sender, receiver) = async_channel::bounded(1);
        assert!(
            LogFileReader::open_with_preview(request, &AtomicBool::new(true), Some(sender))
                .is_err()
        );
        assert!(receiver.try_recv().is_err());
    }

    /// 缓存命中不重排整个队列，短行和空行的结构开销也参与淘汰。
    #[test]
    fn paged_cache_hits_do_not_reorder_and_empty_lines_are_bounded() {
        let mut cache = PagedLineCache::new(PAGED_CACHE_ENTRY_OVERHEAD_BYTES * 2);
        let line = |line_number| PagedLine {
            line_number,
            text: Arc::from(""),
            byte_offset: line_number as u64,
        };
        cache.insert(line(0));
        cache.insert(line(1));
        assert!(cache.get(0).is_some());
        cache.insert(line(2));
        assert!(cache.get(0).is_none());
        assert!(cache.get(1).is_some());
        assert_eq!(cache.lines.len(), 2);
        assert_eq!(cache.order.len(), 2);
        cache.insert(PagedLine {
            text: Arc::from("新内容"),
            ..line(1)
        });
        assert!(cache.get(1).is_none());
        assert!(cache.get(2).is_some());
        cache.clear();
        assert_eq!(cache.used_bytes, 0);
        assert!(cache.get(2).is_none());
    }

    /// 单行超出预算时不留在缓存，后续较小行仍可正常命中。
    #[test]
    fn paged_cache_rejects_oversized_entries_without_retaining_queue_items() {
        let mut cache = PagedLineCache::new(PAGED_CACHE_ENTRY_OVERHEAD_BYTES + 1);
        cache.insert(PagedLine {
            line_number: 0,
            text: Arc::from("超出预算"),
            byte_offset: 0,
        });
        assert!(cache.lines.is_empty());
        assert!(cache.order.is_empty());
        cache.insert(PagedLine {
            line_number: 1,
            text: Arc::from("a"),
            byte_offset: 1,
        });
        assert_eq!(cache.get(1).unwrap().text.as_ref(), "a");
    }
    use super::{
        LARGE_LOG_THRESHOLD_BYTES, LogDocument, LogFileReader, OpenLogRequest, PagedLogDocument,
        split_decoded_lines,
    };
    use crate::config::paths::isolated_test_file_path;
    use crate::loader::SourceLocation;
    use std::fs;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::PathBuf;

    /// 构造隔离的临时日志路径，避免单元测试依赖真实用户目录。
    fn temp_log_path(name: &str) -> PathBuf {
        isolated_test_file_path("log-file-reader", name)
    }

    /// 验证 LF、CRLF、CR 和末尾无换行均能正确拆行。
    #[test]
    fn splits_lines_for_virtual_viewer() {
        let lines = split_decoded_lines("a\r\n[INFO] b\nc\rd");

        assert_eq!(lines, vec!["a", "[INFO] b", "c", "d"]);
        assert!(split_decoded_lines("").is_empty());
        assert_eq!(split_decoded_lines("a\n"), vec!["a"]);
    }

    /// 验证空文件打开成功并返回 0 行。
    #[test]
    fn opens_empty_local_file() {
        let path = temp_log_path("empty.log");
        fs::write(&path, []).expect("应能写入空日志文件");

        let handle = LogFileReader::open(OpenLogRequest {
            location: SourceLocation::LocalPath(path.clone()),
            label: "empty.log".to_string(),
            default_encoding: "UTF-8".to_string(),
        })
        .expect("空日志文件应能打开");

        assert_eq!(handle.line_count(), 0);
        assert!(matches!(handle.document(), LogDocument::InMemory(_)));

        let _ = fs::remove_file(path);
    }

    /// 验证超过阈值的本地文件进入分页模式，不构造完整文本。
    #[test]
    fn opens_large_local_file_as_paged_document() {
        let path = temp_log_path("large.log");
        let mut file = fs::File::create(&path).expect("应能创建大日志文件");
        file.write_all(b"first line\n").expect("应能写入首行");
        file.seek(SeekFrom::Start(LARGE_LOG_THRESHOLD_BYTES + 16))
            .expect("应能创建稀疏文件");
        file.write_all(b"last line").expect("应能写入尾行");
        drop(file);

        let handle = LogFileReader::open(OpenLogRequest {
            location: SourceLocation::LocalPath(path.clone()),
            label: "large.log".to_string(),
            default_encoding: "UTF-8".to_string(),
        })
        .expect("大日志应能以分页模式打开");

        assert!(matches!(handle.document(), LogDocument::Paged(_)));
        assert_eq!(handle.lines(0, 1).unwrap()[0].text, "first line");

        let _ = fs::remove_file(path);
    }

    /// 验证分页文档按已检测编码解码 UTF-16LE 行，避免后续行因缺少 BOM 变成带 NUL 文本。
    #[test]
    fn paged_document_reads_utf16le_lines() {
        let path = temp_log_path("utf16le.log");
        let mut bytes = vec![0xff, 0xfe];
        for unit in "first\n第二\r\nlast".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&path, bytes).expect("应能写入 UTF-16LE 日志");

        let document =
            PagedLogDocument::open(path.clone(), "UTF-8".to_string()).expect("应能打开分页文档");
        let lines = document
            .read_visible_lines(0, 3)
            .expect("应能读取 UTF-16LE 分页行");

        assert_eq!(lines[0].text.as_ref(), "first");
        assert_eq!(lines[1].text.as_ref(), "第二");
        assert_eq!(lines[2].text.as_ref(), "last");

        let _ = fs::remove_file(path);
    }

    /// 验证分页搜索遍历能按行号正反向读取，并支持调用方提前停止。
    #[test]
    fn paged_document_iterates_search_ranges_with_early_stop() {
        let path = temp_log_path("paged-search-range.log");
        fs::write(&path, "alpha\nbeta\nerror\nomega\n").expect("应能写入分页遍历测试日志");
        let document = PagedLogDocument::open(path.clone(), "UTF-8".to_string())
            .expect("应能打开分页遍历测试日志");
        let mut forward = Vec::new();

        let completed = document
            .for_each_line_in_range(1..4, |line| {
                forward.push((line.line_number, line.text));
                forward.len() < 2
            })
            .expect("正向分页遍历应能读取");

        assert!(!completed);
        assert_eq!(
            forward,
            vec![(1, "beta".to_string()), (2, "error".to_string())]
        );

        let mut backward = Vec::new();
        let completed = document
            .for_each_line_in_range_rev(0..3, |line| {
                backward.push((line.line_number, line.text));
                backward.len() < 2
            })
            .expect("反向分页遍历应能读取");

        assert!(!completed);
        assert_eq!(
            backward,
            vec![(2, "error".to_string()), (1, "beta".to_string())]
        );

        let _ = fs::remove_file(path);
    }
}
