// 文件职责: 提取日志阅读区 UI 状态类型定义
// 创建日期: 2026-07-08
// 作者: Argus 开发团队
// 主要功能: 定义日志文本选区、分页滚动、高亮预取和行标记等日志查看状态类型

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use gpui::{Pixels, Point, ScrollHandle, UniformListScrollHandle};

use crate::highlight::{HighlightCache, HighlightLanguage};
use crate::infra::text_selection::TextSelectionGranularity;
use crate::loader::SourceId;
use crate::log_io::line_window::LineWindow;

/// 日志正文中的文本位置，使用行号和字符列表达。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LogTextPosition {
    /// 0 基日志行号。
    pub line_index: usize,
    /// 行内字符列，按 Unicode 标量值计数，避免中文被字节下标截断。
    pub column: usize,
}

/// 日志正文选区，支持跨行复制。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LogTextSelection {
    /// 鼠标按下时的选区锚点。
    pub anchor: LogTextPosition,
    /// 当前拖拽或键盘扩展到的焦点位置。
    pub focus: LogTextPosition,
}

impl LogTextSelection {
    /// 返回选区是否为空。
    pub(crate) fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }

    /// 返回按文档顺序排列后的起止位置。
    pub(crate) fn normalized(&self) -> (LogTextPosition, LogTextPosition) {
        if log_text_position_le(self.anchor, self.focus) {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// 对跨行选区返回整行显示列范围，开放右端在读取或绘制时裁到实际末尾。
    pub(super) fn columns_on_line(&self, line: usize) -> Option<Range<usize>> {
        let (start, end) = self.normalized();
        if !(start.line_index..=end.line_index).contains(&line) {
            return None;
        }
        let left = if line == start.line_index {
            start.column
        } else {
            0
        };
        let right = if line == end.line_index {
            end.column
        } else {
            usize::MAX
        };
        Some(left..right)
    }
}

/// 日志正文拖拽选择状态，记录起始选区和当前拖拽粒度。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LogTextSelectionDrag {
    /// 鼠标按下时形成的基础选区；双击为词，三击为整行。
    pub anchor_range: LogTextSelection,
    /// 当前拖拽粒度，决定后续移动时如何扩展选区。
    pub granularity: TextSelectionGranularity,
}

/// 日志文本拖拽选择的自动滚动状态，记录拖拽中的标签页和最近的指针位置。
#[derive(Clone, Copy, Debug)]
pub(crate) struct LogSelectionAutoscroll {
    /// 正在拖拽选择的标签页 ID。
    pub tab_id: usize,
    /// 最近一次拖拽指针位置（窗口坐标）。
    pub pointer: Point<Pixels>,
}

/// 日志正文中当前被搜索结果激活的命中位置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActiveSearchMatch {
    /// 命中所在来源节点。
    pub source_id: SourceId,
    /// 0 基行号。
    pub line_number: usize,
    /// 命中关键字的字节范围。
    pub match_ranges: Vec<Range<usize>>,
    /// 当前通过上/下一个定位到的单个命中范围；为空时高亮整行所有命中。
    pub active_range: Option<Range<usize>>,
}

/// 分页日志滚动状态，使用 f64 避免超大行数下的像素精度丢失。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PagedLogScrollState {
    /// 纵向滚动像素。
    pub top_px: f64,
    /// 横向滚动像素。
    pub left_px: f64,
}

/// 一屏日志的行列坐标。正文跟随已交付画面的像素偏移，滑块始终跟随最新目标。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PagedLogPrefetchRequest {
    pub source_id: SourceId,
    /// 同一来源重新打开后，旧映射上产生的片段不再可用。
    pub generation: usize,
    pub rows: Range<usize>,
    pub columns: Range<usize>,
    pub fractional_top: f32,
    pub horizontal_offset: Pixels,
    pub viewport_size: gpui::Size<Pixels>,
}

impl PagedLogPrefetchRequest {
    fn same_document(&self, other: &Self) -> bool {
        self.source_id == other.source_id && self.generation == other.generation
    }

    /// 只有当前画面和指针目标之间的完整结果可以过渡。反向时越过指针的结果不能回放。
    fn between(&self, shown: &Self, target: &Self, axis: LogScrollbarAxis) -> bool {
        if !self.same_document(target) || self.viewport_size != target.viewport_size {
            return false;
        }
        let (from, candidate, to) = match axis {
            LogScrollbarAxis::Vertical
                if self.columns == target.columns
                    && self.horizontal_offset == target.horizontal_offset =>
            {
                (shown.rows.start, self.rows.start, target.rows.start)
            }
            LogScrollbarAxis::Horizontal
                if self.rows == target.rows && self.fractional_top == target.fractional_top =>
            {
                (
                    shown.columns.start,
                    self.columns.start,
                    target.columns.start,
                )
            }
            _ => return false,
        };
        (from.min(to)..=from.max(to)).contains(&candidate)
    }

    /// 相同来源的同一代文档才能复用已有的列切片。
    fn covers_columns(&self, visible: &Self) -> bool {
        self.same_document(visible)
            && self.columns.start <= visible.columns.start
            && self.columns.end >= visible.columns.end
    }

    /// 行列同时覆盖可见范围时才允许省略预取。
    fn covers(&self, visible: &Self) -> bool {
        self.covers_columns(visible)
            && self.rows.start <= visible.rows.start
            && self.rows.end >= visible.rows.end
    }

    /// 视口两侧各留一屏，使少量纵向滚动和横向移动都能继续使用同一批结果。
    fn expanded(&self, line_count: usize) -> Self {
        Self {
            rows: self.rows.start.saturating_sub(self.rows.len())
                ..self
                    .rows
                    .end
                    .saturating_add(self.rows.len())
                    .min(line_count),
            columns: self.columns.start.saturating_sub(self.columns.len())
                ..self.columns.end.saturating_add(self.columns.len()),
            ..self.clone()
        }
    }
}

/// 窗口和正文一起交付。正常预取的范围可以大于实际绘制范围。
#[derive(Clone, Debug)]
struct PagedLogPage {
    area: Arc<PagedLogPrefetchRequest>,
    lines: Arc<Vec<LineWindow>>,
}

/// 目标位置、屏幕画面和在途读取相互独立。每个标签至多保留一页已交付内容和一个待接收结果。
#[derive(Clone, Debug, Default)]
pub(crate) struct PagedLogViewport {
    target: Option<PagedLogPrefetchRequest>,
    displayed: Option<PagedLogPrefetchRequest>,
    ready: Option<PagedLogPage>,
    pending: Option<Arc<PagedLogPrefetchRequest>>,
    completed: Option<PagedLogPage>,
    drag: Option<LogScrollbarAxis>,
    from_current_drag: bool,
    failure: Option<String>,
}

impl PagedLogViewport {
    /// 再次按下时，即使方向相同也不得把上次拖动的在途结果用作中间帧。
    pub(crate) fn begin_drag(&mut self, axis: LogScrollbarAxis) {
        self.drag = Some(axis);
        self.from_current_drag = false;
    }

    /// 松手后只接收能够绘制最终位置的结果。
    pub(crate) fn end_drag(&mut self) {
        self.drag = None;
        self.from_current_drag = false;
    }

    /// 后台建完索引即交付首屏，避免从只读预览切到分页视图时出现一帧空行。
    /// 视口尚未测量，列预算覆盖常见窗口及左右预取，实际范围更大时照常补取。
    pub(super) fn first_page(
        handle: &crate::log_io::log_file_reader::LogReaderHandle,
        source_id: SourceId,
        generation: usize,
    ) -> anyhow::Result<Self> {
        const INITIAL_COLUMNS: usize = 512;
        let crate::log_io::log_file_reader::LogDocument::Paged(document) = handle.document() else {
            return Ok(Self::default());
        };
        let area = PagedLogPrefetchRequest {
            source_id,
            generation,
            rows: 0..crate::ui::log_content_view::DEFAULT_VISIBLE_ROWS.min(document.line_count()),
            columns: 0..INITIAL_COLUMNS,
            fractional_top: 0.0,
            horizontal_offset: Pixels::default(),
            viewport_size: gpui::Size::default(),
        };
        let lines = document.viewport(area.rows.clone(), area.columns.clone())?;
        Ok(Self {
            displayed: Some(area.clone()),
            ready: Some(PagedLogPage {
                area: Arc::new(area),
                lines: Arc::new(lines),
            }),
            ..Self::default()
        })
    }

    /// 帧开始时先登记最新指针位置，再接收后台结果，避免反向拖动或松手这一帧出现过冲。
    pub(super) fn request(
        &mut self,
        visible: PagedLogPrefetchRequest,
        line_count: usize,
    ) -> Option<Arc<PagedLogPrefetchRequest>> {
        if self.target.as_ref() != Some(&visible) {
            self.failure = None;
        }
        if self
            .displayed
            .as_ref()
            .is_some_and(|shown| !shown.same_document(&visible))
        {
            self.displayed = None;
            self.ready = None;
        }
        self.accept_completed(&visible);
        self.target = Some(visible.clone());
        if self
            .ready
            .as_ref()
            .is_some_and(|page| page.area.covers(&visible))
        {
            self.displayed = Some(visible);
            return None;
        }
        if visible.rows.is_empty()
            || visible.columns.is_empty()
            || self.failure.is_some()
            || self.pending.is_some()
        {
            return None;
        }

        // 拖动很快就会越过预取边界，先读实际画面。正常滚动时仍多取相邻一屏。
        self.from_current_drag = self.drag.is_some();
        let request = Arc::new(if self.from_current_drag {
            visible
        } else {
            visible.expanded(line_count)
        });
        self.pending = Some(request.clone());
        Some(request)
    }

    /// 优先复用能精确显示目标的现有页。拖动期间允许同一手势内向目标推进的完整中间页。
    fn accept_completed(&mut self, target: &PagedLogPrefetchRequest) {
        let Some(page) = self.completed.take() else {
            return;
        };
        if self
            .ready
            .as_ref()
            .is_some_and(|ready| ready.area.covers(target))
        {
            return;
        }
        if page.area.covers(target) {
            self.ready = Some(page);
        } else if self.from_current_drag
            && let (Some(axis), Some(shown)) = (self.drag, self.displayed.as_ref())
            && page.area.between(shown, target, axis)
        {
            self.displayed = Some(page.area.as_ref().clone());
            self.ready = Some(page);
        }
    }

    /// 只收当前任务，成功结果等下一帧再决定是否展示。失败保留最近的完整画面并显示原因。
    pub(super) fn finish(
        &mut self,
        request: &Arc<PagedLogPrefetchRequest>,
        result: anyhow::Result<Vec<LineWindow>>,
    ) {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, request))
        {
            return;
        }
        self.pending = None;
        let reason = match result {
            Ok(lines) if lines.len() == request.rows.len() => {
                self.completed = Some(PagedLogPage {
                    area: request.clone(),
                    lines: Arc::new(lines),
                });
                return;
            }
            Ok(_) => "分页日志预取结果缺行".to_string(),
            Err(error) => format!("分页日志预取失败：{error:#}"),
        };
        if self
            .target
            .as_ref()
            .is_some_and(|target| request.covers(target))
        {
            self.failure = Some(reason);
        }
    }

    /// 返回可用于本帧绘制、命中测试与选区定位的真实行列和像素偏移。
    pub(crate) fn displayed(&self) -> Option<&PagedLogPrefetchRequest> {
        self.displayed.as_ref()
    }

    /// 只取已显示范围内的文字，绝不将上一屏的正文挂到目标行号上。
    pub(crate) fn displayed_line(&self, number: usize) -> Option<&LineWindow> {
        if !self.displayed.as_ref()?.rows.contains(&number) {
            return None;
        }
        let page = self.ready.as_ref()?;
        page.lines.get(number.checked_sub(page.area.rows.start)?)
    }

    /// 高亮任务只为已到达目标位置的正文排队，过渡期间复用已有颜色。
    pub(crate) fn line_for_highlight(&self, number: usize) -> Option<&LineWindow> {
        if self.drag.is_some() || self.target != self.displayed {
            return None;
        }
        self.displayed_line(number)
    }

    /// 返回当前视口的读取失败原因，移动到其他位置后可重新预取。
    pub(crate) fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}

/// 分页日志可见行高亮后台预取请求标记。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LogHighlightPrefetchRequest {
    /// 预取所属的来源节点 ID。
    pub source_id: SourceId,
    /// 高亮语言。
    pub language: HighlightLanguage,
    /// 起始 0 基行号。
    pub start_line: usize,
    /// 预取行数。
    pub max_lines: usize,
}

/// 单个日志 tab 的阅读区 UI 状态。
#[derive(Clone, Debug)]
pub(crate) struct LogTabViewState {
    /// 小日志 uniform_list 滚动句柄。
    pub scroll_handle: UniformListScrollHandle,
    /// 大日志分页视口测量句柄。
    pub paged_viewport_handle: ScrollHandle,
    /// 大日志分页滚动状态。
    pub paged_scroll: PagedLogScrollState,
    /// 已解码行列窗口及当前在途预取。
    pub paged_viewport: PagedLogViewport,
    /// 当前文本选区。
    pub selection: Option<LogTextSelection>,
    /// 鼠标拖拽选区状态；鼠标释放后清空。
    pub selection_drag: Option<LogTextSelectionDrag>,
    /// 当前 tab 日志正文是否接收键盘复制等快捷键。
    pub is_focused: bool,
    /// 当前 tab 的语法高亮缓存，避免滚动时重复扫描热点行。
    pub highlight_cache: HighlightCache,
    /// 当前正在后台预取的分页日志高亮范围；完成后清空。
    pub pending_highlight_prefetch: Option<LogHighlightPrefetchRequest>,
    /// 当前搜索结果激活后需要在正文中强调的命中行和片段。
    pub active_search_match: Option<ActiveSearchMatch>,
    /// 当前日志页签的行号打点集合，使用 0 基行号并按行号有序保存，便于 F2 循环跳转。
    pub line_markers: BTreeSet<usize>,
    /// 上一次 F2 跳转到的打点行，避免系统按键重复在同一渲染帧内反复命中同一打点。
    pub last_line_marker_jump: Option<usize>,
}

/// 日志正文滚动条方向。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LogScrollbarAxis {
    /// 纵向滚动条。
    Vertical,
    /// 横向滚动条。
    Horizontal,
}

/// 日志正文滚动条拖拽状态。
#[derive(Clone, Copy, Debug)]
pub(crate) struct LogScrollbarDrag {
    /// 被拖动的标签页 ID。
    pub tab_id: usize,
    /// 当前拖动方向。
    pub axis: LogScrollbarAxis,
    /// 鼠标按下点在 thumb 内的相对偏移。
    pub cursor_offset: Pixels,
}

impl Default for LogTabViewState {
    /// 创建默认阅读区状态。
    fn default() -> Self {
        Self {
            scroll_handle: UniformListScrollHandle::new(),
            paged_viewport_handle: ScrollHandle::new(),
            paged_scroll: PagedLogScrollState::default(),
            paged_viewport: PagedLogViewport::default(),
            selection: None,
            selection_drag: None,
            is_focused: false,
            highlight_cache: HighlightCache::default(),
            pending_highlight_prefetch: None,
            active_search_match: None,
            line_markers: BTreeSet::new(),
            last_line_marker_jump: None,
        }
    }
}

/// 判断日志文本位置是否按文档顺序小于等于另一个位置。
pub(super) fn log_text_position_le(left: LogTextPosition, right: LogTextPosition) -> bool {
    left.line_index < right.line_index
        || (left.line_index == right.line_index && left.column <= right.column)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 以固定的来源及打开代次构造可见区，便于检查平移和过期任务。
    fn visible(rows: Range<usize>, columns: Range<usize>) -> PagedLogPrefetchRequest {
        PagedLogPrefetchRequest {
            source_id: SourceId(1),
            generation: 1,
            rows,
            columns,
            fractional_top: 0.0,
            horizontal_offset: Pixels::default(),
            viewport_size: gpui::Size::default(),
        }
    }

    /// 首次渲染可直接读取已校验的正文，来源代次改变后不得复用。
    #[test]
    fn first_page_has_rows_before_the_first_render() {
        use crate::log_io::log_file_reader::{
            LARGE_LOG_THRESHOLD_BYTES, LogFileReader, OpenLogRequest,
        };
        use std::io::Write;

        let dir = crate::config::paths::temporary_test_dir("first-page");
        let path = dir.path().join("first.log");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"first\r\nsecond\n").unwrap();
        file.set_len(LARGE_LOG_THRESHOLD_BYTES + 1).unwrap();
        drop(file);
        let handle = LogFileReader::open(OpenLogRequest {
            location: crate::loader::SourceLocation::LocalPath(path),
            label: "first.log".into(),
            default_encoding: "UTF-8".into(),
        })
        .unwrap();
        let mut viewport = PagedLogViewport::first_page(&handle, SourceId(1), 1).unwrap();
        assert!(viewport.request(visible(0..3, 0..192), 3).is_none());
        assert_eq!(viewport.line_for_highlight(0).unwrap().text, "first");
        assert_eq!(viewport.line_for_highlight(1).unwrap().text, "second");
        assert_eq!(viewport.line_for_highlight(2).unwrap().text.len(), 512);
        let mut newer = visible(0..3, 0..192);
        newer.generation = 2;
        assert!(viewport.request(newer, 3).is_some());
        assert!(viewport.line_for_highlight(0).is_none());
    }

    /// 小幅平移复用预取窗口，横向越界或文档已重新打开时不能显示旧片段。
    #[test]
    fn viewport_reuses_only_matching_rows_columns_and_generation() {
        let mut state = PagedLogViewport::default();
        let request = state.request(visible(0..2, 8..12), 3).unwrap();
        assert_eq!(request.rows, 0..3);
        assert_eq!(request.columns, 4..16);
        let lines = request
            .rows
            .clone()
            .map(|number| LineWindow {
                text: format!("第{number}行"),
                ..Default::default()
            })
            .collect();
        state.finish(&request, Ok(lines));
        assert!(state.request(visible(1..3, 12..16), 3).is_none());
        assert_eq!(state.line_for_highlight(2).unwrap().text, "第2行");
        assert_eq!(state.line_for_highlight(3), None);
        let moved = state.request(visible(1..3, 13..17), 3).unwrap();
        assert!(state.line_for_highlight(1).is_none());
        let mut reopened = visible(0..2, 8..12);
        reopened.generation += 1;
        assert!(state.request(reopened.clone(), 3).is_none());
        state.finish(&moved, Ok(vec![LineWindow::default(); 3]));
        assert!(state.line_for_highlight(1).is_none());
        assert!(state.request(reopened, 3).is_some());
    }

    /// 用真实行号构造可区分的文本，验证预取边界与屏幕坐标不会混淆。
    fn deliver(state: &mut PagedLogViewport, area: &Arc<PagedLogPrefetchRequest>) {
        let lines = area
            .rows
            .clone()
            .map(|row| LineWindow {
                text: format!("第{row}行"),
                start_column: area.columns.start,
                start_byte: area.columns.start,
            })
            .collect();
        state.finish(area, Ok(lines));
    }

    fn shown_page() -> PagedLogViewport {
        let mut state = PagedLogViewport::default();
        let mut initial = visible(10..15, 0..20);
        initial.fractional_top = 5.0;
        let area = state.request(initial.clone(), 1000).unwrap();
        assert_eq!(area.rows, 5..20);
        deliver(&mut state, &area);
        assert!(state.request(initial, 1000).is_none());
        state
    }

    fn assert_displayed(state: &PagedLogViewport, first: usize) {
        let frame = state.displayed().unwrap();
        assert_eq!(frame.rows, first..first + 5);
        for number in frame.rows.clone() {
            assert_eq!(
                state.displayed_line(number).unwrap().text,
                format!("第{number}行")
            );
        }
        assert!(state.displayed_line(first + 5).is_none());
    }

    /// 连续远跳时保留上一屏，并让同向中间结果先显示。反向时不得过冲，松手后只认最终位置。
    #[test]
    fn drag_shows_intermediate_pages_and_rejects_overshoot_and_late_results() {
        let mut state = shown_page();
        state.begin_drag(LogScrollbarAxis::Vertical);
        let first = state.request(visible(150..155, 0..20), 1000).unwrap();
        assert_eq!(first.rows, 150..155);
        assert_displayed(&state, 10);
        assert_eq!(state.displayed().unwrap().fractional_top, 5.0);
        assert!(state.request(visible(400..405, 0..20), 1000).is_none());
        deliver(&mut state, &first);
        assert_displayed(&state, 10);
        let second = state.request(visible(500..505, 0..20), 1000).unwrap();
        assert_displayed(&state, 150);
        assert!(state.line_for_highlight(150).is_none());
        deliver(&mut state, &second);
        let third = state.request(visible(300..305, 0..20), 1000).unwrap();
        assert_displayed(&state, 150);
        deliver(&mut state, &third);
        state.end_drag();
        let released = visible(850..855, 0..20);
        let last = state.request(released.clone(), 1000).unwrap();
        assert_displayed(&state, 150);
        deliver(&mut state, &last);
        assert!(state.request(released, 1000).is_none());
        assert_displayed(&state, 850);
        assert_eq!(state.line_for_highlight(850).unwrap().text, "第850行");
    }

    /// 水平拖动也必须沿用已显示列和残余像素，旧手势的返回值不得跨手势预览。
    #[test]
    fn horizontal_drag_keeps_pixel_offsets_and_does_not_replay_another_drag() {
        let mut state = shown_page();
        state.begin_drag(LogScrollbarAxis::Horizontal);
        let mut mid = visible(10..15, 200..220);
        mid.horizontal_offset = gpui::px(-4.0);
        let first = state.request(mid.clone(), 1000).unwrap();
        deliver(&mut state, &first);
        let next = state.request(visible(10..15, 400..420), 1000).unwrap();
        assert_eq!(state.displayed(), Some(&mid));
        assert_eq!(state.displayed_line(10).unwrap().start_column, 200);
        state.end_drag();
        state.begin_drag(LogScrollbarAxis::Horizontal);
        deliver(&mut state, &next);
        let last = state.request(visible(10..15, 800..820), 1000).unwrap();
        assert_eq!(state.displayed(), Some(&mid));
        state.end_drag();
        state.finish(&last, Err(anyhow::anyhow!("读取中断")));
        assert_eq!(state.displayed(), Some(&mid));
        assert!(state.failure().unwrap().contains("读取中断"));
        let mut other = visible(10..15, 800..820);
        other.generation += 1;
        assert!(state.request(other, 1000).is_some());
        assert!(state.displayed().is_none());
        assert!(state.displayed_line(10).is_none());
    }

    /// 拖动期间窗口尺寸变化时只允许显示完整的新范围。原任务的中间结果不能裁掉新增的行。
    #[test]
    fn changed_layout_skips_intermediate_results_and_recovers_after_a_failed_read() {
        let mut state = shown_page();
        state.begin_drag(LogScrollbarAxis::Vertical);
        let first = state.request(visible(100..105, 0..20), 1000).unwrap();
        deliver(&mut state, &first);
        let mut resized = visible(450..457, 0..20);
        resized.viewport_size.height = gpui::px(150.0);
        let enlarged = state.request(resized.clone(), 1000).unwrap();
        assert_displayed(&state, 10);
        state.finish(&enlarged, Ok(vec![LineWindow::default(); 6]));
        assert!(state.request(resized, 1000).is_none());
        assert!(state.failure().unwrap().contains("缺行"));
        assert_displayed(&state, 10);
        state.end_drag();
        let retry = visible(600..605, 0..20);
        let area = state.request(retry.clone(), 1000).unwrap();
        assert!(state.failure().is_none());
        deliver(&mut state, &area);
        assert!(state.request(retry, 1000).is_none());
        assert_displayed(&state, 600);
    }

    /// 同一标签同一时刻只允许一次读取，快速远跳合并至最新目标，失败后不能在每帧重试。
    #[test]
    fn viewport_drops_stale_work_and_does_not_loop_after_failure() {
        let mut state = PagedLogViewport::default();
        let first = state.request(visible(0..1, 0..20), 20).unwrap();
        assert!(state.request(visible(4..5, 0..20), 20).is_none());
        let latest = visible(9..10, 0..20);
        assert!(state.request(latest.clone(), 20).is_none());
        state.finish(&first, Err(anyhow::anyhow!("原页已失效")));
        assert_eq!(state.failure(), None);
        let request = state.request(latest.clone(), 20).unwrap();
        assert_eq!(request.rows, 8..11);
        state.finish(&first, Ok(Vec::new()));
        assert!(state.request(latest.clone(), 20).is_none());
        state.finish(&request, Err(anyhow::anyhow!("读取中断")));
        assert!(state.failure().unwrap().contains("读取中断"));
        assert!(state.request(latest, 20).is_none());
        let retry = state.request(visible(10..11, 0..20), 20).unwrap();
        assert_eq!(state.failure(), None);
        state.finish(&retry, Ok(Vec::new()));
        assert!(state.failure().unwrap().contains("缺行"));
    }
}
