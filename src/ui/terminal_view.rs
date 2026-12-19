//! 文件职责：渲染 SSH 终端标签页的右侧内容面板。
//! 创建日期：2026-06-26
//! 修改日期：2026-10-15
//! 作者：Argus 开发团队
//! 主要功能：展示连接状态、远程终端输出，并将键盘输入转发给终端会话。

use std::ops::Range;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt, AnyElement, Bounds, Context, CursorStyle, FontWeight, HighlightStyle,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    ScrollWheelEvent, SharedString, StyledText, TextRun, UnderlineStyle, Window, canvas, div,
    prelude::*, px, rgb,
};

use crate::app::ArgusApp;
use crate::fonts::{ARGUS_LOG_FONT_FAMILY, ARGUS_UI_FONT_FAMILY};
use crate::remote::terminal::{
    TerminalCellStyle, TerminalColor, TerminalGridPosition, TerminalScreenLine,
    TerminalScreenSnapshot, TerminalSessionState, TerminalStatus, TerminalTextSelection,
};
use crate::remote::terminal_input::{
    TerminalKeyModifiers, TerminalMouseButton, TerminalMouseEvent, TerminalMouseEventKind,
};
use crate::theme::AppTheme;
use crate::ui::components::connection_lost::render_connection_lost_panel;
use crate::ui::components::scrollbar::{scroll_area_hover_handler, with_scrollbar_visibility};

mod native_input;

/// 终端正文行高。
pub(crate) const TERMINAL_LINE_HEIGHT: f32 = 18.0;
/// 终端正文字号。
const TERMINAL_FONT_SIZE: f32 = 12.0;
/// 终端正文水平内边距，给光标和边缘保留轻微呼吸感。
const TERMINAL_HORIZONTAL_PADDING: f32 = 12.0;
/// 终端正文垂直内边距，避免第一行贴住状态栏。
const TERMINAL_VERTICAL_PADDING: f32 = 10.0;
/// 终端最小行数，避免极窄窗口下向远端发送不可用尺寸。
const TERMINAL_MIN_ROWS: u16 = 4;
/// 终端最小列数，避免极窄窗口下向远端发送不可用尺寸。
const TERMINAL_MIN_COLS: u16 = 20;
/// 终端最大行数，限制异常窗口尺寸导致远端 PTY 被放大过度。
const TERMINAL_MAX_ROWS: u16 = 240;
/// 终端最大列数，限制异常窗口尺寸导致远端 PTY 被放大过度。
const TERMINAL_MAX_COLS: u16 = 400;
/// 终端历史滚动条宽度，和日志查看滚动条保持一致。
const TERMINAL_SCROLLBAR_WIDTH: f32 = 5.0;
/// 终端历史滚动条距离边缘的留白。
const TERMINAL_SCROLLBAR_PADDING: f32 = 4.0;
/// 终端历史滚动条滑块最小高度，和日志查看滚动条保持一致。
const TERMINAL_SCROLLBAR_MIN_THUMB: f32 = 32.0;

/// 渲染 SSH 终端面板。
pub(crate) fn render(
    app: &ArgusApp,
    session_id: usize,
    window: &mut Window,
    cx: &mut Context<ArgusApp>,
) -> impl IntoElement {
    let theme = app.theme.clone();
    let Some(session) = app.terminal_sessions.get(&session_id) else {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(theme.foreground_muted))
            .child("终端会话不存在")
            .into_any_element();
    };
    // 连接断开/失败后整窗展示状态面板：保留旧终端画面会让用户无法判断是卡顿还是断开。
    if matches!(
        session.status,
        TerminalStatus::Disconnected | TerminalStatus::Failed
    ) {
        let status_label = if session.status == TerminalStatus::Disconnected {
            "SSH 连接已断开"
        } else {
            "SSH 连接失败"
        };
        let message = session.message.clone();
        return render_connection_lost_panel(
            "ssh-terminal-connection-lost",
            status_label,
            message,
            &theme,
            cx.listener(move |app, _, _, cx| {
                app.reconnect_terminal_session(session_id, cx);
                cx.notify();
            }),
        )
        .into_any_element();
    }
    let focus_handle = app
        .input_focus_handles
        .as_ref()
        .map(|handles| handles.terminal.clone());
    // 焦点事件（1004）：与上次上报状态不同时在当前更新周期结束时回写，避免在渲染期间修改应用状态。
    let is_terminal_focused = app
        .input_focus_handles
        .as_ref()
        .is_some_and(|handles| handles.terminal.is_focused(window));
    if session.reported_focus != Some(is_terminal_focused) {
        let entity = cx.entity();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |app, cx| {
                let is_focused = app
                    .input_focus_handles
                    .as_ref()
                    .is_some_and(|handles| handles.terminal.is_focused(window));
                app.report_terminal_focus(session_id, is_focused);
                cx.notify();
            });
        });
    }

    div()
        .id("ssh-terminal-view")
        .size_full()
        .flex()
        .flex_col()
        .bg(rgb(theme.content))
        .when_some(focus_handle.clone(), |this, focus_handle| {
            this.track_focus(&focus_handle)
        })
        .focusable()
        .on_click(cx.listener(move |app, _, window, cx| {
            if let Some(handles) = app.input_focus_handles.as_ref() {
                handles.terminal.focus(window);
            }
            cx.stop_propagation();
            cx.notify();
        }))
        .on_key_down(cx.listener(move |app, event: &KeyDownEvent, _, cx| {
            if app.handle_terminal_key(&event.keystroke, cx) {
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .child(render_terminal_body(session, app, window, cx))
        .into_any_element()
}

/// 渲染终端正文区域；正文文本使用 GPUI 文本元素渲染，避免 canvas 文字发虚。
fn render_terminal_body(
    session: &TerminalSessionState,
    app: &ArgusApp,
    window: &mut Window,
    cx: &mut Context<ArgusApp>,
) -> impl IntoElement {
    let theme = app.theme.clone();
    let metrics = terminal_metrics(window);
    let session_id = session.id;
    let current_rows = session.rows;
    let current_cols = session.cols;
    let viewport_handle = session.viewport_scroll.clone();
    let viewport_bounds = viewport_handle.bounds();
    let snapshot = session.screen_snapshot();
    let placeholder = terminal_placeholder(session, &snapshot);
    let scrollbar_metrics = terminal_scrollbar_metrics(viewport_bounds, &snapshot, metrics);
    let is_terminal_focused = app
        .input_focus_handles
        .as_ref()
        .is_some_and(|handles| handles.terminal.is_focused(window));
    let current_cell_size = session.cell_size();
    let entity = cx.entity();

    div()
        .on_children_prepainted({
            let viewport_handle = viewport_handle.clone();
            move |_, window, _| {
                let bounds = viewport_handle.bounds();
                if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
                    return;
                }
                let metrics = terminal_metrics(window);
                let desired_rows = terminal_rows_for_bounds(bounds, metrics.line_height);
                let desired_cols = terminal_cols_for_bounds(bounds, metrics.cell_width);
                let desired_cell_size = (
                    f32::from(metrics.line_height).round() as u16,
                    f32::from(metrics.cell_width).round() as u16,
                );
                if desired_rows == current_rows
                    && desired_cols == current_cols
                    && Some(desired_cell_size) == current_cell_size
                {
                    return;
                }
                let entity = entity.clone();
                window.on_next_frame(move |_, cx| {
                    entity.update(cx, |app, cx| {
                        app.resize_terminal_session(session_id, desired_rows, desired_cols);
                        app.set_terminal_cell_size(
                            session_id,
                            f32::from(desired_cell_size.0),
                            f32::from(desired_cell_size.1),
                        );
                        cx.notify();
                    });
                });
            }
        })
        .id("ssh-terminal-body")
        .debug_selector(|| "ssh-terminal-body".to_string())
        .relative()
        .flex_1()
        .min_h(px(0.0))
        .overflow_hidden()
        .bg(rgb(theme.content))
        .on_hover(scroll_area_hover_handler("terminal".to_string()))
        .cursor(CursorStyle::IBeam)
        .track_scroll(&viewport_handle)
        .on_scroll_wheel(
            cx.listener(move |app, event: &ScrollWheelEvent, window, cx| {
                cx.stop_propagation();
                let line_delta = terminal_scroll_line_delta(event);
                // 远端鼠标模式开启时滚轮按鼠标事件上报；按住 Shift 保留本地回滚。
                if app.terminal_forwards_mouse(session_id, event.modifiers.shift) {
                    let horizontal_delta = terminal_scroll_horizontal_delta(event);
                    let direction = if line_delta > 0.0 {
                        TerminalMouseButton::WheelUp
                    } else if line_delta < 0.0 {
                        TerminalMouseButton::WheelDown
                    } else if horizontal_delta > 0.0 {
                        TerminalMouseButton::WheelLeft
                    } else if horizontal_delta < 0.0 {
                        TerminalMouseButton::WheelRight
                    } else {
                        return;
                    };
                    let metrics = terminal_metrics(window);
                    if let Some((col, row)) =
                        terminal_mouse_cell_from_pointer(app, session_id, event.position, metrics)
                    {
                        app.send_terminal_mouse_event(
                            session_id,
                            TerminalMouseEvent {
                                kind: TerminalMouseEventKind::Press,
                                button: Some(direction),
                                modifiers: terminal_key_modifiers(event.modifiers),
                                col,
                                row,
                            },
                        );
                        cx.notify();
                    }
                    return;
                }
                if app.scroll_terminal_scrollback(session_id, line_delta) {
                    // 拖拽时滚轮也会移动文字；指针未移动仍需将焦点扩展到新的缓冲区位置。
                    if app.is_terminal_selection_drag_active(session_id)
                        && let Some(position) = terminal_position_from_pointer(
                            app,
                            session_id,
                            event.position,
                            terminal_metrics(window),
                        )
                    {
                        app.update_terminal_selection(session_id, position);
                    }
                    cx.notify();
                }
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |app, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                app.open_terminal_context_menu(session_id, event.position);
                cx.notify();
            }),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if let Some(handles) = app.input_focus_handles.as_ref() {
                    handles.terminal.focus(window);
                }
                let metrics = terminal_metrics(window);
                // 远端鼠标模式开启时把按下事件交给远端程序；Shift 保留本地选择。
                if app.terminal_forwards_mouse(session_id, event.modifiers.shift) {
                    if let Some((col, row)) =
                        terminal_mouse_cell_from_pointer(app, session_id, event.position, metrics)
                    {
                        app.forward_terminal_mouse_press(
                            session_id,
                            TerminalMouseButton::Left,
                            terminal_key_modifiers(event.modifiers),
                            col,
                            row,
                        );
                        cx.notify();
                    }
                    return;
                }
                if let Some(position) =
                    terminal_position_from_pointer(app, session_id, event.position, metrics)
                {
                    app.begin_terminal_selection(session_id, position, event.click_count);
                    cx.notify();
                }
            }),
        )
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                if !app.terminal_forwards_mouse(session_id, event.modifiers.shift) {
                    return;
                }
                let metrics = terminal_metrics(window);
                if let Some((col, row)) =
                    terminal_mouse_cell_from_pointer(app, session_id, event.position, metrics)
                {
                    cx.stop_propagation();
                    app.forward_terminal_mouse_press(
                        session_id,
                        TerminalMouseButton::Middle,
                        terminal_key_modifiers(event.modifiers),
                        col,
                        row,
                    );
                    cx.notify();
                }
            }),
        )
        .on_mouse_move(cx.listener(move |app, event: &MouseMoveEvent, window, cx| {
            // 远端鼠标模式：拖动时上报移动事件；AnyMotion 模式还上报未按键的悬停移动。
            if app.terminal_forwards_mouse(session_id, event.modifiers.shift)
                && (event.dragging() || app.terminal_mouse_reports_any_motion(session_id))
            {
                let button = event.pressed_button.and_then(gpui_mouse_button_to_terminal);
                let metrics = terminal_metrics(window);
                if let Some((col, row)) =
                    terminal_mouse_cell_from_pointer(app, session_id, event.position, metrics)
                {
                    app.send_terminal_mouse_event(
                        session_id,
                        TerminalMouseEvent {
                            kind: TerminalMouseEventKind::Motion,
                            button,
                            modifiers: terminal_key_modifiers(event.modifiers),
                            col,
                            row,
                        },
                    );
                }
                return;
            }

            if !event.dragging() {
                return;
            }

            let mut handled = false;
            if let Some(metrics) = scrollbar_metrics {
                let bounds = app
                    .terminal_sessions
                    .get(&session_id)
                    .map(|session| session.viewport_scroll.bounds())
                    .unwrap_or_default();
                handled |= app.drag_terminal_scrollbar(
                    session_id,
                    f32::from(event.position.y),
                    f32::from(bounds.top()),
                    f32::from(metrics.track_start),
                    f32::from(metrics.track_length),
                    f32::from(metrics.thumb_length),
                    metrics.max_scrollback_offset,
                );
            }

            if app.is_terminal_selection_drag_active(session_id) {
                let metrics = terminal_metrics(window);
                if let Some(position) =
                    terminal_position_from_pointer(app, session_id, event.position, metrics)
                {
                    handled |= app.update_terminal_selection(session_id, position);
                }
            }

            if handled {
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |app, event: &MouseUpEvent, window, cx| {
                if handle_terminal_pointer_release(
                    app,
                    session_id,
                    TerminalMouseButton::Left,
                    event.position,
                    event.modifiers,
                    window,
                ) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |app, event: &MouseUpEvent, window, cx| {
                if handle_terminal_pointer_release(
                    app,
                    session_id,
                    TerminalMouseButton::Left,
                    event.position,
                    event.modifiers,
                    window,
                ) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Middle,
            cx.listener(move |app, event: &MouseUpEvent, window, cx| {
                if handle_terminal_pointer_release(
                    app,
                    session_id,
                    TerminalMouseButton::Middle,
                    event.position,
                    event.modifiers,
                    window,
                ) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }),
        )
        .child(if let Some(placeholder) = placeholder {
            render_terminal_placeholder(placeholder, &theme).into_any_element()
        } else {
            render_terminal_screen(&snapshot, session_id, metrics, is_terminal_focused, &theme)
                .into_any_element()
        })
        .when(session.status == TerminalStatus::Connected, |this| {
            this.child(native_input::render(session, &snapshot, metrics, app, cx))
        })
        .when_some(scrollbar_metrics, |this, metrics| {
            this.child(render_terminal_scrollbar(
                session_id,
                viewport_bounds,
                metrics,
                &theme,
                cx,
            ))
        })
        .child(render_terminal_selection_autoscroll_sensor(session_id, cx))
}

/// 渲染终端拖拽选择自动滚动传感器。
///
/// 说明：与日志视图同一范式——正文元素的 `on_mouse_move` 在指针拖出视口后不再触发，
/// 这里通过 canvas 注册窗口级监听，让拖拽选择越过视口顶/底边缘时仍能持续记录指针位置
/// 并驱动自动滚动；canvas 不参与命中测试，不影响正文和滚动条的鼠标事件。
fn render_terminal_selection_autoscroll_sensor(
    session_id: usize,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let entity = cx.entity();
    canvas(
        |_, _, _| (),
        move |_, _, window: &mut Window, _| {
            window.on_mouse_event({
                let entity = entity.clone();
                move |event: &MouseMoveEvent, phase, window, cx| {
                    if !phase.bubble() || !event.dragging() {
                        return;
                    }
                    let entity_id = entity.entity_id();
                    let started = entity.update(cx, |app, app_cx| {
                        app.track_terminal_selection_autoscroll_pointer(
                            session_id,
                            event.position,
                            window,
                            app_cx,
                        )
                    });
                    if started {
                        cx.notify(entity_id);
                    }
                }
            });
        },
    )
    .absolute()
    .size_full()
    .into_any_element()
}

/// 根据当前窗口字体环境测量终端等宽单元格。
pub(crate) fn terminal_metrics(window: &mut Window) -> TerminalMetrics {
    let mut text_style = window.text_style();
    text_style.font_family = ARGUS_LOG_FONT_FAMILY.into();
    text_style.font_size = px(TERMINAL_FONT_SIZE).into();
    text_style.font_weight = FontWeight::NORMAL;
    let font_size = text_style.font_size.to_pixels(window.rem_size());
    let run = TextRun {
        len: 1,
        font: text_style.font(),
        color: rgb(0xffffff).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = window
        .text_system()
        .shape_line(SharedString::from("W"), font_size, &[run], None);

    TerminalMetrics {
        cell_width: shaped.width.max(px(1.0)),
        line_height: px(TERMINAL_LINE_HEIGHT),
    }
}

/// 终端单元格测量结果。
#[derive(Clone, Copy)]
pub(crate) struct TerminalMetrics {
    /// 单个终端列宽。
    cell_width: Pixels,
    /// 单行高度。
    line_height: Pixels,
}

/// 终端历史滚动条几何指标。
#[derive(Clone, Copy)]
struct TerminalScrollbarMetrics {
    /// 滑块相对正文顶部的起始位置。
    thumb_start: Pixels,
    /// 滑块长度。
    thumb_length: Pixels,
    /// 滚动轨道相对正文顶部的起始位置。
    track_start: Pixels,
    /// 滚动轨道长度。
    track_length: Pixels,
    /// 最大 scrollback 偏移。
    max_scrollback_offset: usize,
}

/// 根据正文区域高度计算远程 PTY 行数。
fn terminal_rows_for_bounds(bounds: Bounds<Pixels>, line_height: Pixels) -> u16 {
    let available_height = (f32::from(bounds.size.height) - TERMINAL_VERTICAL_PADDING * 2.0)
        .max(f32::from(line_height));
    ((available_height / f32::from(line_height)).floor() as u16)
        .clamp(TERMINAL_MIN_ROWS, TERMINAL_MAX_ROWS)
}

/// 根据正文区域宽度计算远程 PTY 列数。
fn terminal_cols_for_bounds(bounds: Bounds<Pixels>, cell_width: Pixels) -> u16 {
    let available_width = (f32::from(bounds.size.width) - TERMINAL_HORIZONTAL_PADDING * 2.0)
        .max(f32::from(cell_width));
    ((available_width / f32::from(cell_width)).floor() as u16)
        .clamp(TERMINAL_MIN_COLS, TERMINAL_MAX_COLS)
}

/// 根据终端历史量和当前偏移计算滚动条位置。
fn terminal_scrollbar_metrics(
    bounds: Bounds<Pixels>,
    snapshot: &TerminalScreenSnapshot,
    terminal_metrics: TerminalMetrics,
) -> Option<TerminalScrollbarMetrics> {
    let max_offset = snapshot.max_scrollback_offset;
    if max_offset == 0 || bounds.size.height <= px(0.0) {
        return None;
    }

    let viewport_len = bounds.size.height;
    let max_scroll = terminal_metrics.line_height * max_offset as f32;
    let content_len = viewport_len + max_scroll;
    let track_start = px(TERMINAL_SCROLLBAR_PADDING);
    let track_length = (viewport_len - px(TERMINAL_SCROLLBAR_PADDING * 2.0)).max(px(1.0));
    let min_thumb = px(TERMINAL_SCROLLBAR_MIN_THUMB).min(track_length);
    let thumb_length = (viewport_len * (viewport_len / content_len)).clamp(min_thumb, track_length);
    let movable = (track_length - thumb_length).max(px(0.0));
    let offset_from_top = max_offset.saturating_sub(snapshot.scrollback_offset.min(max_offset));
    let scroll_ratio =
        ((terminal_metrics.line_height * offset_from_top as f32) / max_scroll).clamp(0.0, 1.0);
    let thumb_start = track_start + movable * scroll_ratio;

    Some(TerminalScrollbarMetrics {
        thumb_start,
        thumb_length,
        track_start,
        track_length,
        max_scrollback_offset: max_offset,
    })
}

/// 把平台滚轮事件转换为终端 scrollback 行数；正数表示查看更早的输出。
fn terminal_scroll_line_delta(event: &ScrollWheelEvent) -> f32 {
    let pixel_delta = event.delta.pixel_delta(px(TERMINAL_LINE_HEIGHT));
    f32::from(pixel_delta.y) / TERMINAL_LINE_HEIGHT
}

/// 把平台滚轮事件转换为终端水平滚动行数；正数表示查看更左侧的内容。
fn terminal_scroll_horizontal_delta(event: &ScrollWheelEvent) -> f32 {
    let pixel_delta = event.delta.pixel_delta(px(TERMINAL_LINE_HEIGHT));
    f32::from(pixel_delta.x) / TERMINAL_LINE_HEIGHT
}

/// 连接中或失败时，如果屏幕没有远端内容，则展示状态提示。
fn terminal_placeholder(
    session: &TerminalSessionState,
    snapshot: &TerminalScreenSnapshot,
) -> Option<String> {
    if !snapshot.runs.is_empty() || session.status == TerminalStatus::Connected {
        return None;
    }
    Some(
        session
            .message
            .clone()
            .unwrap_or_else(|| "等待远程终端输出...".to_string()),
    )
}

/// 渲染空终端状态提示。
fn render_terminal_placeholder(text: String, theme: &AppTheme) -> impl IntoElement {
    div()
        .absolute()
        .left(px(TERMINAL_HORIZONTAL_PADDING))
        .top(px(TERMINAL_VERTICAL_PADDING))
        .font_family(ARGUS_UI_FONT_FAMILY)
        .text_size(px(TERMINAL_FONT_SIZE))
        .line_height(px(TERMINAL_LINE_HEIGHT))
        .text_color(rgb(theme.foreground_muted))
        .child(text)
}

/// 渲染当前终端屏幕文本、颜色、选区和光标。
fn render_terminal_screen(
    snapshot: &TerminalScreenSnapshot,
    session_id: usize,
    metrics: TerminalMetrics,
    is_terminal_focused: bool,
    theme: &AppTheme,
) -> impl IntoElement {
    let content_width =
        px(TERMINAL_HORIZONTAL_PADDING * 2.0) + metrics.cell_width * snapshot.cols as f32;
    let content_height =
        px(TERMINAL_VERTICAL_PADDING * 2.0) + metrics.line_height * snapshot.rows as f32;

    div()
        .relative()
        .size_full()
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .w(content_width)
                .h(content_height)
                .pt(px(TERMINAL_VERTICAL_PADDING))
                .pl(px(TERMINAL_HORIZONTAL_PADDING))
                .children(
                    snapshot
                        .lines
                        .iter()
                        .enumerate()
                        .map(|(row, line)| {
                            render_terminal_line(row as u16, line, snapshot, theme)
                                .into_any_element()
                        })
                        .collect::<Vec<_>>(),
                ),
        )
        .when(!snapshot.is_cursor_hidden && is_terminal_focused, |this| {
            this.child(render_terminal_cursor(snapshot, session_id, metrics, theme))
        })
}

/// 渲染一行终端文本，并合成 ANSI 颜色、背景色和当前选区高亮。
fn render_terminal_line(
    row: u16,
    line: &TerminalScreenLine,
    snapshot: &TerminalScreenSnapshot,
    theme: &AppTheme,
) -> impl IntoElement {
    let highlights = terminal_line_highlights(row, line, snapshot, theme);
    let text_element = if highlights.is_empty() {
        line.text.clone().into_any_element()
    } else {
        StyledText::new(line.text.clone())
            .with_highlights(highlights)
            .into_any_element()
    };

    div()
        .h(px(TERMINAL_LINE_HEIGHT))
        .line_height(px(TERMINAL_LINE_HEIGHT))
        .font_family(ARGUS_LOG_FONT_FAMILY)
        .text_size(px(TERMINAL_FONT_SIZE))
        .text_color(rgb(theme.foreground))
        .whitespace_nowrap()
        .child(text_element)
}

/// 合成终端行内所有非重叠高亮范围，选区覆盖 ANSI 背景。
fn terminal_line_highlights(
    row: u16,
    line: &TerminalScreenLine,
    snapshot: &TerminalScreenSnapshot,
    theme: &AppTheme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let selection_range =
        terminal_selection_column_range_for_row(snapshot.selection, row, snapshot.cols)
            .map(|range| line.byte_range_for_columns(range))
            .filter(|range| range.start < range.end);
    let mut highlights = Vec::new();

    for run in snapshot.runs.iter().filter(|run| run.row == row) {
        let run_range = line.byte_range_for_columns(run.start_col..run.start_col + run.cols);
        if run_range.start >= run_range.end {
            continue;
        }
        for visible_range in subtract_optional_range(run_range, selection_range.as_ref()) {
            highlights.push((visible_range, terminal_highlight_style(run.style, theme)));
        }
    }

    if let Some(selection_range) = selection_range {
        highlights.push((
            selection_range,
            HighlightStyle {
                background_color: Some(rgb(theme.selection).into()),
                color: Some(rgb(theme.foreground).into()),
                ..Default::default()
            },
        ));
    }

    highlights.sort_by_key(|(range, _)| range.start);
    highlights
}

/// 返回当前行被终端选区覆盖的列范围。
fn terminal_selection_column_range_for_row(
    selection: Option<TerminalTextSelection>,
    row: u16,
    cols: u16,
) -> Option<Range<u16>> {
    let selection = selection?;
    let row = usize::from(row);
    let (start, end) = selection.normalized();
    if row < start.row || row > end.row {
        return None;
    }

    let range = if start.row == end.row {
        start.col..end.col
    } else if row == start.row {
        start.col..cols
    } else if row == end.row {
        0..end.col
    } else {
        0..cols
    };

    (range.start < range.end).then_some(range)
}

/// 从基础高亮范围中扣除选区范围，避免 StyledText 收到重叠 highlight。
fn subtract_optional_range(
    range: Range<usize>,
    protected: Option<&Range<usize>>,
) -> Vec<Range<usize>> {
    let Some(protected) = protected else {
        return vec![range];
    };
    if protected.end <= range.start || protected.start >= range.end {
        return vec![range];
    }

    let mut ranges = Vec::new();
    if range.start < protected.start {
        ranges.push(range.start..protected.start.min(range.end));
    }
    if protected.end < range.end {
        ranges.push(protected.end.max(range.start)..range.end);
    }
    ranges
        .into_iter()
        .filter(|range| range.start < range.end)
        .collect()
}

/// 将终端样式转换为 GPUI 文本高亮样式。
fn terminal_highlight_style(style: TerminalCellStyle, theme: &AppTheme) -> HighlightStyle {
    let (foreground, background) = resolved_terminal_colors(style, theme);
    HighlightStyle {
        color: Some(rgb(foreground).into()),
        background_color: (background != theme.background).then_some(rgb(background).into()),
        font_weight: style.is_bold.then_some(FontWeight::BOLD),
        underline: style.is_underline.then_some(UnderlineStyle {
            color: Some(rgb(foreground).into()),
            thickness: px(1.0),
            wavy: false,
        }),
        ..Default::default()
    }
}

/// 渲染终端线条光标；样式、宽度、高度和闪烁频率与输入框光标保持一致。
fn render_terminal_cursor(
    snapshot: &TerminalScreenSnapshot,
    session_id: usize,
    metrics: TerminalMetrics,
    theme: &AppTheme,
) -> impl IntoElement {
    let cursor_row = snapshot.cursor_row.min(snapshot.rows.saturating_sub(1));
    let cursor_col = snapshot.cursor_col.min(snapshot.cols);
    div()
        .id(SharedString::from(format!("terminal-cursor-{session_id}")))
        .absolute()
        .left(px(TERMINAL_HORIZONTAL_PADDING) + metrics.cell_width * cursor_col as f32)
        .top(px(TERMINAL_VERTICAL_PADDING) + metrics.line_height * cursor_row as f32 + px(1.0))
        .w(px(1.0))
        .h((metrics.line_height - px(2.0)).max(px(1.0)))
        .bg(rgb(theme.foreground))
        .with_animation(
            ("terminal-cursor-blink", session_id),
            Animation::new(Duration::from_millis(900))
                .repeat()
                .with_easing(gpui::pulsating_between(0.08, 1.0)),
            |this, opacity| this.opacity(opacity),
        )
}

/// 渲染终端历史滚动条滑块；终端和日志查看一样不绘制背景轨道。
fn render_terminal_scrollbar(
    session_id: usize,
    viewport_bounds: Bounds<Pixels>,
    metrics: TerminalScrollbarMetrics,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let thumb = div()
        .id(SharedString::from(format!(
            "terminal-scrollbar-{session_id}"
        )))
        .absolute()
        .top(metrics.thumb_start)
        .right(px(TERMINAL_SCROLLBAR_PADDING))
        .w(px(TERMINAL_SCROLLBAR_WIDTH))
        .h(metrics.thumb_length)
        .rounded_lg()
        .bg(rgb(theme.foreground_muted))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let cursor_offset =
                    f32::from(event.position.y - viewport_bounds.top() - metrics.thumb_start);
                app.begin_terminal_scrollbar_drag(session_id, cursor_offset);
                cx.notify();
            }),
        );
    with_scrollbar_visibility(thumb, "terminal", 0.38).into_any_element()
}

/// 把鼠标位置转换为 1 基终端鼠标单元格坐标；越界时夹紧到网格内。
fn terminal_mouse_cell_from_pointer(
    app: &ArgusApp,
    session_id: usize,
    position: gpui::Point<Pixels>,
    metrics: TerminalMetrics,
) -> Option<(u16, u16)> {
    let grid_position = terminal_position_from_pointer(app, session_id, position, metrics)?;
    let session = app.terminal_sessions.get(&session_id)?;
    if session.rows == 0 || session.cols == 0 {
        return None;
    }
    let col = grid_position.col.min(session.cols.saturating_sub(1)) + 1;
    let row = grid_position.row.min(session.rows.saturating_sub(1)) + 1;
    Some((col, row))
}

/// 把 GPUI 修饰键转换为终端输入修饰键快照。
fn terminal_key_modifiers(modifiers: gpui::Modifiers) -> TerminalKeyModifiers {
    TerminalKeyModifiers {
        shift: modifiers.shift,
        alt: modifiers.alt,
        control: modifiers.control,
        platform: modifiers.platform,
        function: modifiers.function,
    }
}

/// 把按住状态的 GPUI 鼠标按钮转换为终端鼠标按钮。
fn gpui_mouse_button_to_terminal(button: MouseButton) -> Option<TerminalMouseButton> {
    match button {
        MouseButton::Left => Some(TerminalMouseButton::Left),
        MouseButton::Middle => Some(TerminalMouseButton::Middle),
        MouseButton::Right => Some(TerminalMouseButton::Right),
        _ => None,
    }
}

/// 处理终端正文的鼠标释放：远端鼠标转发优先，其次结束本地选择与滚动条拖拽。
///
/// 返回值：是否消费了本次事件。
fn handle_terminal_pointer_release(
    app: &mut ArgusApp,
    session_id: usize,
    button: TerminalMouseButton,
    position: gpui::Point<Pixels>,
    modifiers: gpui::Modifiers,
    window: &mut Window,
) -> bool {
    if !app.terminal_has_pending_mouse_button(session_id, button) {
        return app.finish_terminal_selection(session_id)
            | app.finish_terminal_scrollbar_drag(session_id);
    }
    let metrics = terminal_metrics(window);
    if let Some((col, row)) = terminal_mouse_cell_from_pointer(app, session_id, position, metrics) {
        app.forward_terminal_mouse_release(
            session_id,
            button,
            terminal_key_modifiers(modifiers),
            col,
            row,
        );
    }
    true
}

/// 把鼠标位置转换为当前终端屏幕行列。
pub(crate) fn terminal_position_from_pointer(
    app: &ArgusApp,
    session_id: usize,
    position: gpui::Point<Pixels>,
    metrics: TerminalMetrics,
) -> Option<TerminalGridPosition> {
    let session = app.terminal_sessions.get(&session_id)?;
    if session.rows == 0 || session.cols == 0 {
        return None;
    }
    let bounds = session.viewport_scroll.bounds();
    if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
        return None;
    }

    let local_x = f32::from(position.x - bounds.left()) - TERMINAL_HORIZONTAL_PADDING;
    let local_y = f32::from(position.y - bounds.top()) - TERMINAL_VERTICAL_PADDING;
    let col = if local_x <= 0.0 {
        0
    } else {
        (local_x / f32::from(metrics.cell_width)).floor() as u16
    }
    .min(session.cols);
    let row = if local_y <= 0.0 {
        0
    } else {
        (local_y / f32::from(metrics.line_height)).floor() as u16
    }
    .min(session.rows.saturating_sub(1));

    Some(TerminalGridPosition { row, col })
}

/// 根据终端样式和主题解析最终前景/背景色。
fn resolved_terminal_colors(style: TerminalCellStyle, theme: &AppTheme) -> (u32, u32) {
    let mut foreground = terminal_color_to_rgb(style.fg, theme.foreground, style.is_bold);
    let mut background = terminal_color_to_rgb(style.bg, theme.background, false);
    if style.is_inverse {
        std::mem::swap(&mut foreground, &mut background);
    }
    if style.is_dim {
        foreground = dim_rgb(foreground);
    }
    (foreground, background)
}

/// 将终端颜色转换为 RGB 数值。
fn terminal_color_to_rgb(color: TerminalColor, default_color: u32, is_bold: bool) -> u32 {
    match color {
        TerminalColor::Default => default_color,
        TerminalColor::Rgb(red, green, blue) => rgb_value(red, green, blue),
        TerminalColor::Indexed(index) => terminal_indexed_color(index, is_bold),
    }
}

/// 解析 ANSI 16 色和 xterm 256 色索引。
fn terminal_indexed_color(index: u8, is_bold: bool) -> u32 {
    const ANSI_COLORS: [u32; 16] = [
        0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666,
        0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
    ];
    if index < 16 {
        let adjusted_index = if is_bold && index < 8 {
            index + 8
        } else {
            index
        };
        return ANSI_COLORS[adjusted_index as usize];
    }
    if index <= 231 {
        let cube_index = index - 16;
        let red = color_cube_component(cube_index / 36);
        let green = color_cube_component((cube_index / 6) % 6);
        let blue = color_cube_component(cube_index % 6);
        return rgb_value(red, green, blue);
    }
    let level = 8 + (index - 232) * 10;
    rgb_value(level, level, level)
}

/// xterm 6x6x6 色块单通道值。
fn color_cube_component(value: u8) -> u8 {
    if value == 0 { 0 } else { 55 + value * 40 }
}

/// 合成 RGB 数值。
fn rgb_value(red: u8, green: u8, blue: u8) -> u32 {
    ((red as u32) << 16) | ((green as u32) << 8) | blue as u32
}

/// 将暗淡文本压低亮度，模拟 SGR dim 效果。
fn dim_rgb(color: u32) -> u32 {
    let red = ((color >> 16) & 0xff) as u8;
    let green = ((color >> 8) & 0xff) as u8;
    let blue = (color & 0xff) as u8;
    rgb_value(
        (red as f32 * 0.62) as u8,
        (green as f32 * 0.62) as u8,
        (blue as f32 * 0.62) as u8,
    )
}
