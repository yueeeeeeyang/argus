//! 文件职责：渲染日志分析工作区的主内容区域。
//! 创建日期：2026-06-09
//! 修改日期：2026-10-29
//! 作者：Argus 开发团队
//! 主要功能：按行虚拟渲染日志正文、分析页和 RDP 远程桌面，大日志只读取当前可见页。

use std::ops::Range;

use crate::app::{
    ArgusApp, LOG_VIEWER_TEXT_LEFT_PADDING, LOG_VIEWER_TEXT_RIGHT_PADDING, LogScrollbarAxis,
    LogScrollbarDrag, SEARCH_RESULT_PANEL_HEIGHT_MIN, SEARCH_RESULT_PANEL_RESERVED_HEIGHT,
    SearchResultListItem, SearchResultScrollbarAxis, SearchResultScrollbarDrag, SearchRunKind,
    TabKind, log_viewer_display_text, log_viewer_line_number_width,
};
use crate::fonts::ARGUS_LOG_FONT_FAMILY;
use crate::highlight::{
    HighlightCache, HighlightLanguage, HighlightSpan, detect_highlight_language,
    language_uses_document_state,
};
use crate::infra::perf::PerfSpan;
use crate::infra::text_selection::{
    byte_index_for_character, char_column_for_byte_index, character_count, slice_character_range,
};
use crate::log_io::log_file_reader::{LogDocument, LogOpenState, LogReaderHandle};
use crate::search::search_task::SearchTaskState;
use crate::theme::AppTheme;
use crate::ui::components::icon::ArgusIcon;
use crate::ui::components::icon::render_icon;
use crate::ui::components::icon_button::{IconButtonSize, render_icon_button};
use crate::ui::components::loading_spinner::render_loading_spinner;
use crate::ui::jstack_analysis_view;
use crate::ui::rdp_session_view;
use crate::ui::remote_file_manager_view;
use crate::ui::runtime_analysis_view;
use crate::ui::terminal_view;
use gpui::{
    Animation, AnimationExt, AnyElement, Context, HighlightStyle, IntoElement, KeyDownEvent,
    ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ScrollWheelEvent, SharedString, StyledText, Window, canvas, div, point, prelude::*, px, rgb,
    uniform_list,
};
use std::time::Duration;

/// 日志正文固定行高；虚拟列表和分页窗口都依赖该值稳定换算。
const LOG_VIEWER_ROW_HEIGHT: f32 = 20.0;
/// 行号右侧打点标记尺寸；保持较小尺寸避免干扰行号读取。
const LOG_LINE_MARKER_SIZE: f32 = 5.0;
/// 行号打点距离行号列右侧的间距。
const LOG_LINE_MARKER_RIGHT: f32 = 5.0;
/// 首帧视口未测量时的默认渲染行数。
const DEFAULT_VISIBLE_ROWS: usize = 80;
/// 自绘滚动条宽度。
const LOG_SCROLLBAR_WIDTH: f32 = 5.0;
/// 自绘滚动条轨道起点一侧的边距；轨道末端按对向滑块占用宽度预留，见 `scrollbar_metrics`。
const LOG_SCROLLBAR_PADDING: f32 = 4.0;
/// 自绘滚动条贴合面板边框一侧的留白（像素）；为 0 时滚动条紧贴内容区边缘。
const LOG_SCROLLBAR_EDGE_INSET: f32 = 0.0;
/// 自绘滚动条最小滑块长度。
const LOG_SCROLLBAR_MIN_THUMB: f32 = 32.0;
/// 搜索结果面板固定行高。
const SEARCH_RESULT_ROW_HEIGHT: f32 = 28.0;
/// 搜索结果列表最小内容宽度，超出面板宽度时启用横向滚动条。
const SEARCH_RESULT_ROW_MIN_WIDTH: f32 = 760.0;
/// 搜索结果行左侧行号列宽度。
const SEARCH_RESULT_LINE_LABEL_WIDTH: f32 = 78.0;
/// 搜索结果行横向内边距总和。
const SEARCH_RESULT_ROW_HORIZONTAL_PADDING: f32 = 24.0;
/// 搜索结果行固定列间距。
const SEARCH_RESULT_ROW_GAP_WIDTH: f32 = 8.0;
/// 搜索结果中 ASCII 字符的宽度估算，用于提前撑开横向滚动内容。
const SEARCH_RESULT_ASCII_CHAR_WIDTH: f32 = 7.4;
/// 搜索结果中中文等宽字符的宽度估算，避免混排内容在面板中提前换行。
const SEARCH_RESULT_WIDE_CHAR_WIDTH: f32 = 13.0;
/// 搜索结果预览最大字符数；不截断结果数量，只限制单行预览渲染成本。
const SEARCH_RESULT_PREVIEW_MAX_CHARS: usize = 420;
/// 搜索结果预览中命中点前后的上下文字符数。
const SEARCH_RESULT_PREVIEW_CONTEXT_CHARS: usize = 160;
/// 分页日志横向切片的额外字符缓冲，避免轻微估算误差导致滚动边缘露白。
const PAGED_LOG_HORIZONTAL_OVERSCAN_COLUMNS: usize = 96;

mod log_lines;
mod scrollbars;
mod search_results;
mod text_helpers;

pub(crate) use log_lines::*;
pub(crate) use scrollbars::*;
pub(crate) use search_results::*;
pub(crate) use text_helpers::*;

/// 滚动条渲染和拖拽所需的度量数据。
#[derive(Clone, Copy, Debug)]
pub(crate) struct LogScrollbarMetrics {
    /// 滑块起点。
    thumb_start: gpui::Pixels,
    /// 滑块长度。
    thumb_length: gpui::Pixels,
    /// 轨道起点。
    track_start: gpui::Pixels,
    /// 轨道长度。
    track_length: gpui::Pixels,
    /// 最大滚动距离。
    max_scroll: gpui::Pixels,
}

/// 分页日志单行实际交给 GPUI 渲染的可见文本切片。
#[derive(Clone, Debug)]
pub(crate) struct LogVisibleText {
    /// 当前切片文本。
    text: String,
    /// 当前切片在完整展示文本中的字符范围。
    char_range: Range<usize>,
}

/// 渲染日志内容区。
///
/// 参数说明：
/// - `app`：应用状态，提供日志文档、主题和状态提示。
/// - `cx`：应用上下文，用于内容区工具按钮和日志选择事件。
///
/// 返回值：GPUI 元素树；真实来源会按读取状态展示加载、失败或逐行日志。
pub(crate) fn render(
    app: &mut ArgusApp,
    window: &mut Window,
    cx: &mut Context<ArgusApp>,
) -> impl IntoElement {
    let theme = app.theme.clone();

    // 搜索结果面板改由 `main_window` 作为玻璃板直挂子元素渲染，与内容面板完全贴合。
    div().size_full().flex().flex_col().overflow_hidden().child(
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(render_content_body(app, &theme, window, cx)),
    )
}

/// 根据当前内容状态渲染主体区域。
fn search_progress_text(app: &ArgusApp) -> String {
    let progress = &app.log_search.progress;
    let scope = app.log_search.scope;
    let progress_part = match scope {
        crate::search::search_engine::SearchScope::CurrentFile => {
            format!("行进度 {}/{}", progress.scanned_lines, progress.total_lines)
        }
        crate::search::search_engine::SearchScope::Directory
        | crate::search::search_engine::SearchScope::SelectedFiles => {
            format!(
                "文件进度 {}/{}",
                progress.scanned_files, progress.total_files
            )
        }
    };
    let current = progress
        .current_path
        .as_ref()
        .map(|path| format!("，当前：{path}"))
        .unwrap_or_default();
    format!(
        "{}，{}，结果 {} 条{}",
        scope.label(),
        progress_part,
        app.log_search.results.len(),
        current
    )
}

/// 渲染内容区空状态或未读取提示。
fn render_empty_state(title: &str, detail: &str, app: &ArgusApp, theme: &AppTheme) -> AnyElement {
    render_empty_state_with_leading(title, detail, None, app, theme)
}

/// 渲染带加载图标的内容区提示。
fn render_loading_state(
    title: &str,
    detail: &str,
    source_id: crate::loader::SourceId,
    app: &ArgusApp,
    theme: &AppTheme,
) -> AnyElement {
    render_empty_state_with_leading(
        title,
        detail,
        Some(render_loading_spinner(
            ("log-reading-spinner", source_id.0),
            theme.foreground_muted,
            16.0,
        )),
        app,
        theme,
    )
}

/// 来源完整加载进度条轨道宽度；进度条为不定态动画，宽度只决定视觉效果。
const SOURCE_LOAD_PROGRESS_TRACK_WIDTH: f32 = 320.0;
/// 来源完整加载进度条滑动段宽度。
const SOURCE_LOAD_PROGRESS_SEGMENT_WIDTH: f32 = 120.0;
/// 来源完整加载进度条滑动段单次滑出时长。
const SOURCE_LOAD_PROGRESS_DURATION_MS: u64 = 1200;

/// 渲染来源完整加载进度界面：旋转图标、不定态进度条、已扫描节点数和正在处理的位置。
///
/// 加载期间旧日志工作区已被卸载，内容区以此界面明确反馈后台扫描进展。
fn render_source_load_progress(app: &ArgusApp, theme: &AppTheme) -> AnyElement {
    let detail_font_size = app.log_content_font_size;
    let title_font_size = detail_font_size + 4.0;
    let progress = app.source_load_progress.clone().unwrap_or_default();
    let detail = match progress.phase {
        crate::loader::SourceLoadPhase::Materializing => {
            if progress.current.is_empty() {
                format!("正在物化日志到工作目录…已处理 {} 项", progress.scanned)
            } else {
                format!(
                    "正在物化日志（已处理 {} 项），当前：{}",
                    progress.scanned,
                    source_load_current_display(&progress.current)
                )
            }
        }
        crate::loader::SourceLoadPhase::Scanning => {
            if progress.current.is_empty() {
                format!("正在准备扫描…已扫描 {} 项", progress.scanned)
            } else {
                format!(
                    "已扫描 {} 项，当前：{}",
                    progress.scanned,
                    source_load_current_display(&progress.current)
                )
            }
        }
    };

    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .bg(rgb(theme.content))
        .child(
            div()
                .w(px(520.0))
                .max_w_full()
                .px_6()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .text_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .text_size(px(title_font_size))
                        .text_color(rgb(theme.foreground))
                        .child(render_loading_spinner(
                            ("source-load-spinner", app.source_load_generation),
                            theme.foreground_muted,
                            16.0,
                        ))
                        .child("正在加载日志".to_string()),
                )
                .child(
                    div()
                        .w(px(SOURCE_LOAD_PROGRESS_TRACK_WIDTH))
                        .h(px(4.0))
                        .rounded_full()
                        .bg(rgb(theme.border))
                        .relative()
                        .overflow_hidden()
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .h_full()
                                .w(px(SOURCE_LOAD_PROGRESS_SEGMENT_WIDTH))
                                .rounded_full()
                                .bg(rgb(theme.info))
                                .with_animation(
                                    ("source-load-progress", app.source_load_generation),
                                    Animation::new(Duration::from_millis(
                                        SOURCE_LOAD_PROGRESS_DURATION_MS,
                                    ))
                                    .repeat(),
                                    move |segment, progress| {
                                        segment.left(px(-SOURCE_LOAD_PROGRESS_SEGMENT_WIDTH
                                            + progress
                                                * (SOURCE_LOAD_PROGRESS_TRACK_WIDTH
                                                    + SOURCE_LOAD_PROGRESS_SEGMENT_WIDTH)))
                                    },
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .overflow_hidden()
                        .text_size(px(detail_font_size))
                        .text_color(rgb(theme.foreground_muted))
                        .child(detail),
                ),
        )
        .into_any_element()
}

/// 提取当前处理位置的展示文本：只保留末尾两级路径分量（目录/文件名），
/// 完整路径前缀对定位进度没有帮助，精简后详情行能在内容区内完整显示。
fn source_load_current_display(current: &str) -> String {
    let trimmed = current.trim_end_matches(['/', '\\']);
    let mut segments = trimmed.rsplit(['/', '\\']);
    let Some(file_name) = segments.next() else {
        return String::new();
    };
    match segments.next() {
        Some(parent) if !parent.is_empty() => format!("{parent}/{file_name}"),
        _ => file_name.to_string(),
    }
}

/// 渲染内容区居中提示，可选在标题前追加一个状态图标。
fn render_empty_state_with_leading(
    title: &str,
    detail: &str,
    leading: Option<AnyElement>,
    app: &ArgusApp,
    theme: &AppTheme,
) -> AnyElement {
    let detail_font_size = app.log_content_font_size;
    let title_font_size = detail_font_size + 4.0;
    let title_row = div()
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .text_size(px(title_font_size))
        .text_color(rgb(theme.foreground))
        .children(leading)
        .child(title.to_string());

    div()
        .debug_selector(|| "log-content-empty-state".to_string())
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .bg(rgb(theme.content))
        .child(
            div()
                .w(px(520.0))
                .max_w_full()
                .px_6()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .text_center()
                .child(title_row)
                .child(
                    div()
                        .text_size(px(detail_font_size))
                        .text_color(rgb(theme.foreground_muted))
                        .child(detail.to_string()),
                ),
        )
        .into_any_element()
}

/// 计算分页视口当前应该渲染的行数。
fn visible_row_capacity(viewport_height: gpui::Pixels) -> usize {
    if viewport_height <= px(0.0) {
        return DEFAULT_VISIBLE_ROWS;
    }

    ((f32::from(viewport_height) / LOG_VIEWER_ROW_HEIGHT).ceil() as usize + 2).clamp(1, 400)
}

/// 计算分页日志最大纵向滚动像素。
fn paged_vertical_max_scroll(line_count: usize, viewport_height: gpui::Pixels) -> f64 {
    let content_height = line_count as f64 * LOG_VIEWER_ROW_HEIGHT as f64;
    let viewport_height = f64::from(viewport_height).max(0.0);
    (content_height - viewport_height).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight::HighlightTokenKind;

    /// 验证选区覆盖语法高亮中段时，只覆盖被选中的范围，两侧语法颜色仍会保留。
    #[test]
    fn selection_splits_overlapping_syntax_highlight() {
        let theme = AppTheme::dark();
        let highlights = merge_log_line_highlights(
            vec![HighlightSpan {
                range: 0..15,
                kind: HighlightTokenKind::StackClass,
            }],
            Some(5..9),
            None,
            None,
            &theme,
        );
        let ranges = highlights
            .iter()
            .map(|(range, _)| range.clone())
            .collect::<Vec<_>>();

        assert_eq!(ranges, vec![0..5, 5..9, 9..15]);
    }

    /// 搜索覆盖语法色，当前命中可区分；选区仍优先于两种搜索命中。
    #[test]
    fn search_and_selection_highlights_keep_priority_without_overlap() {
        let theme = AppTheme::dark();
        let highlights = merge_log_line_highlights(
            vec![HighlightSpan {
                range: 0..20,
                kind: HighlightTokenKind::StackClass,
            }],
            Some(7..11),
            Some(vec![12..15, 2..4, 6..9]),
            Some(6..9),
            &theme,
        );
        let ranges = highlights
            .iter()
            .map(|(range, _)| range.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            ranges,
            vec![0..2, 2..4, 4..6, 6..7, 7..11, 11..12, 12..15, 15..20]
        );
        assert!(highlights[3].1.underline.is_some());
        assert!(highlights[1].1.underline.is_none());
        assert_eq!(
            highlights[4].1.background_color,
            Some(rgb(theme.selection).into())
        );
        assert!(highlights[0].1.background_color.is_none());
    }

    /// 大量稀疏命中切开同一语法区间时应保留完整结果，不反复遍历已生成的片段。
    #[test]
    fn long_syntax_span_supports_twenty_thousand_search_highlights() {
        let match_count = crate::search::preview_search::PREVIEW_SEARCH_MATCH_LIMIT;
        let theme = AppTheme::dark();
        let highlights = merge_log_line_highlights(
            vec![HighlightSpan {
                range: 0..match_count * 2 + 1,
                kind: HighlightTokenKind::StackClass,
            }],
            None,
            Some(
                (0..match_count)
                    .map(|index| index * 2 + 1..index * 2 + 2)
                    .collect(),
            ),
            None,
            &theme,
        );
        assert_eq!(highlights.len(), match_count * 2 + 1);
        for (index, (range, style)) in highlights.iter().enumerate() {
            assert_eq!(*range, index..index + 1);
            assert_eq!(style.background_color.is_some(), index % 2 == 1);
        }
    }

    /// 无效空范围不应产生 GPUI 高亮；完全覆盖语法的选区只保留选区本身。
    #[test]
    fn empty_and_covering_highlight_ranges_are_handled() {
        let theme = AppTheme::dark();
        assert!(
            merge_log_line_highlights(
                Vec::new(),
                Some(2..2),
                Some(std::iter::once(3..3).collect()),
                None,
                &theme
            )
            .is_empty()
        );
        let highlights = merge_log_line_highlights(
            vec![HighlightSpan {
                range: 5..10,
                kind: HighlightTokenKind::StackClass,
            }],
            Some(0..20),
            Some(std::iter::once(6..8).collect()),
            Some(6..8),
            &theme,
        );
        assert_eq!(highlights.len(), 1);
        assert_eq!(highlights[0].0, 0..20);
        assert_eq!(
            highlights[0].1.background_color,
            Some(rgb(theme.selection).into())
        );
    }

    /// 验证横竖滚动条同时出现时，轨道末端为对向滑块预留宽度，两个滑块不在角落重叠。
    #[test]
    fn scrollbar_track_end_clears_cross_axis_thumb() {
        let viewport = px(400.0);
        let metrics = scrollbar_metrics(viewport, px(2000.0), px(800.0), true, px(60.0))
            .expect("内容超出视口时应计算滚动条");

        let track_end = metrics.track_start + metrics.track_length;
        let thumb_end_max = track_end;
        let cross_axis_thumb_start = viewport - px(LOG_SCROLLBAR_WIDTH + LOG_SCROLLBAR_EDGE_INSET);
        assert!(
            thumb_end_max <= cross_axis_thumb_start + px(0.01),
            "滑块最远端不应进入对向滚动条区域：thumb_end={thumb_end_max:?}, cross_start={cross_axis_thumb_start:?}"
        );
    }

    /// 验证搜索跳转行背景不再复用文本选区色，避免选中当前行时视觉混淆。
    #[test]
    fn active_search_line_background_differs_from_selection() {
        let theme = AppTheme::dark();
        let background = active_search_line_background(&theme);

        assert_ne!(background, theme.selection);
        assert_ne!(background, theme.content);
        assert_eq!(blend_rgb(0x000000, 0xffffff, 0.5), 0x808080);
    }

    /// 验证分页长行可按展示列直接截取，并保持 tab 展开为 4 个空格。
    #[test]
    fn paged_visible_text_slices_raw_line_without_full_expansion() {
        let visible = visible_log_text_from_raw("ab\tcdef", Some(&(2..8)));

        assert_eq!(visible.text, "    cd");
        assert_eq!(visible.char_range, 2..8);
    }

    /// 验证当前处理位置只展示末尾两级路径分量，精简后详情行可完整显示。
    #[test]
    fn source_load_current_display_keeps_last_two_segments() {
        assert_eq!(
            source_load_current_display("/Users/me/Downloads/pack.zip!/2026-09-23/server.log"),
            "2026-09-23/server.log"
        );
        assert_eq!(source_load_current_display("logs/app.log"), "logs/app.log");
        assert_eq!(source_load_current_display("app.log"), "app.log");
        assert_eq!(
            source_load_current_display("C:\\logs\\2026-09-23\\server.log"),
            "2026-09-23/server.log"
        );
        assert_eq!(source_load_current_display("logs/"), "logs");
        assert_eq!(source_load_current_display(""), "");
    }
}
