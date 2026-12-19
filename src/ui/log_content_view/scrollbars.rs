use super::*;
use crate::ui::components::scrollbar::with_scrollbar_visibility;

pub(crate) fn render_in_memory_scrollbars(
    tab_id: usize,
    state: &crate::app::LogTabViewState,
    line_number_width: f32,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> Vec<AnyElement> {
    let scroll_state = state.scroll_handle.0.as_ref().borrow();
    let bounds = scroll_state.base_handle.bounds();
    let Some(size) = scroll_state.last_item_size else {
        return Vec::new();
    };
    let offset = scroll_state.base_handle.offset();
    let scroll_handle = scroll_state.base_handle.clone();
    drop(scroll_state);

    let mut scrollbars = Vec::new();
    if let Some(metrics) = scrollbar_metrics(
        size.item.height,
        size.contents.height,
        -offset.y,
        false,
        px(0.0),
    ) {
        scrollbars.push(render_scrollbar_thumb(
            tab_id,
            LogScrollbarAxis::Vertical,
            metrics,
            bounds,
            scroll_handle.clone(),
            None,
            theme,
            cx,
        ));
    }
    if let Some(metrics) = scrollbar_metrics(
        size.item.width,
        size.contents.width,
        -offset.x,
        true,
        px(line_number_width),
    ) {
        scrollbars.push(render_scrollbar_thumb(
            tab_id,
            LogScrollbarAxis::Horizontal,
            metrics,
            bounds,
            scroll_handle,
            None,
            theme,
            cx,
        ));
    }

    scrollbars
}

/// 渲染分页日志的横纵滚动条。
pub(crate) fn render_paged_scrollbars(
    app: &ArgusApp,
    tab_id: usize,
    handle: &LogReaderHandle,
    state: &crate::app::LogTabViewState,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> Vec<AnyElement> {
    let bounds = state.paged_viewport_handle.bounds();
    let viewport = bounds.size;
    if viewport.width <= px(0.0) || viewport.height <= px(0.0) {
        return Vec::new();
    }

    let line_number_width = log_viewer_line_number_width(handle.line_count());
    let content_width =
        estimated_log_content_width(handle, line_number_width, app.log_content_font_size);
    let content_height = px(handle.line_count() as f32 * LOG_VIEWER_ROW_HEIGHT);
    let mut scrollbars = Vec::new();

    if let Some(metrics) = scrollbar_metrics(
        viewport.height,
        content_height,
        px(state.paged_scroll.top_px as f32),
        false,
        px(0.0),
    ) {
        scrollbars.push(render_scrollbar_thumb(
            tab_id,
            LogScrollbarAxis::Vertical,
            metrics,
            bounds,
            state.paged_viewport_handle.clone(),
            Some(PagedScrollRange {
                current: state.paged_scroll.top_px,
                maximum: paged_vertical_max_scroll(handle.line_count(), viewport.height),
            }),
            theme,
            cx,
        ));
    }
    if let Some(metrics) = scrollbar_metrics(
        viewport.width,
        content_width,
        px(state.paged_scroll.left_px as f32),
        true,
        px(line_number_width),
    ) {
        scrollbars.push(render_scrollbar_thumb(
            tab_id,
            LogScrollbarAxis::Horizontal,
            metrics,
            bounds,
            state.paged_viewport_handle.clone(),
            Some(PagedScrollRange {
                current: state.paged_scroll.left_px,
                maximum: crate::app::paged_log_horizontal_max_scroll(
                    handle.estimated_longest_display_columns(),
                    app.log_content_font_size,
                    handle.line_count(),
                    f64::from(viewport.width),
                ),
            }),
            theme,
            cx,
        ));
    }

    scrollbars
}

/// 计算滚动条滑块位置。
pub(crate) fn scrollbar_metrics(
    viewport_len: gpui::Pixels,
    content_len: gpui::Pixels,
    scroll_offset: gpui::Pixels,
    horizontal: bool,
    leading_gutter: gpui::Pixels,
) -> Option<LogScrollbarMetrics> {
    if viewport_len <= px(0.0) || content_len <= viewport_len {
        return None;
    }
    let max_scroll = content_len - viewport_len;
    let track_start = if horizontal {
        leading_gutter + px(LOG_SCROLLBAR_PADDING)
    } else {
        px(LOG_SCROLLBAR_PADDING)
    };
    // 轨道末端按对向滚动条滑块的贴边占用宽度预留，避免两个滑块滚到尽头时在角落重叠。
    let track_end_inset = LOG_SCROLLBAR_WIDTH + LOG_SCROLLBAR_EDGE_INSET;
    let reserved = track_start + px(track_end_inset);
    let track_length = (viewport_len - reserved).max(px(1.0));
    let min_thumb = px(LOG_SCROLLBAR_MIN_THUMB).min(track_length);
    let thumb_length = (viewport_len * (viewport_len / content_len)).clamp(min_thumb, track_length);
    let movable = (track_length - thumb_length).max(px(0.0));
    let scroll_ratio = (scroll_offset / max_scroll).clamp(0.0, 1.0);
    let thumb_start = track_start + movable * scroll_ratio;

    Some(LogScrollbarMetrics {
        thumb_start,
        thumb_length,
        track_start,
        track_length,
        max_scroll,
    })
}

/// 保留本帧滑块对应的文档位置，避免将大日志的偏移量经由屏幕像素降精度。
#[derive(Clone, Copy)]
struct PagedScrollRange {
    current: f64,
    maximum: f64,
}

impl PagedScrollRange {
    /// 按本帧轨道和窗口内的指针位置计算目标。按下时的滑块内偏移在整个拖动期间不变。
    fn drag_target(
        self,
        metrics: LogScrollbarMetrics,
        pointer: gpui::Pixels,
        viewport_start: gpui::Pixels,
        thumb_start: gpui::Pixels,
        cursor_offset: gpui::Pixels,
    ) -> f64 {
        let travel = f64::from(metrics.track_length) - f64::from(metrics.thumb_length);
        // 滑块布局可能已取整，原地松手时反算屏幕坐标会让超大日志跳动多行。
        if travel <= 0.0 || pointer - thumb_start == cursor_offset {
            return self.current;
        }
        let distance = f64::from(pointer)
            - f64::from(viewport_start)
            - f64::from(cursor_offset)
            - f64::from(metrics.track_start);
        (distance / travel).clamp(0.0, 1.0) * self.maximum
    }
}

/// 渲染单个滚动条滑块，并在拖动时写回对应滚动状态。
fn render_scrollbar_thumb(
    tab_id: usize,
    axis: LogScrollbarAxis,
    metrics: LogScrollbarMetrics,
    viewport_bounds: gpui::Bounds<gpui::Pixels>,
    scroll_handle: gpui::ScrollHandle,
    paged_range: Option<PagedScrollRange>,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let entity = cx.entity();
    let is_horizontal = axis == LogScrollbarAxis::Horizontal;
    let mut thumb = div()
        .id(SharedString::from(format!(
            "log-scrollbar-{tab_id}-{axis:?}"
        )))
        .absolute()
        .rounded_lg()
        .bg(rgb(theme.foreground_muted));

    thumb = if is_horizontal {
        thumb
            .left(metrics.thumb_start)
            .bottom(px(LOG_SCROLLBAR_EDGE_INSET))
            .w(metrics.thumb_length)
            .h(px(LOG_SCROLLBAR_WIDTH))
    } else {
        thumb
            .top(metrics.thumb_start)
            .right(px(LOG_SCROLLBAR_EDGE_INSET))
            .w(px(LOG_SCROLLBAR_WIDTH))
            .h(metrics.thumb_length)
    };

    let thumb = thumb.child(
        canvas(
            |_, _, _| (),
            move |thumb_bounds, _, window: &mut Window, _| {
                let (viewport_start, thumb_start) = if is_horizontal {
                    (viewport_bounds.left(), thumb_bounds.left())
                } else {
                    (viewport_bounds.top(), thumb_bounds.top())
                };
                let pointer_on_axis = move |position: gpui::Point<gpui::Pixels>| {
                    if is_horizontal {
                        position.x
                    } else {
                        position.y
                    }
                };
                window.on_mouse_event({
                    let entity = entity.clone();
                    move |event: &MouseDownEvent, phase, _, cx| {
                        if !phase.bubble()
                            || event.button != MouseButton::Left
                            || !thumb_bounds.contains(&event.position)
                        {
                            return;
                        }
                        cx.stop_propagation();
                        entity.update(cx, |app, _| {
                            if paged_range.is_some()
                                && let Some(state) = app.log_tab_view_state_mut(tab_id)
                            {
                                state.paged_viewport.begin_drag(axis);
                            }
                            app.log_scrollbar_drag = Some(LogScrollbarDrag {
                                tab_id,
                                axis,
                                cursor_offset: pointer_on_axis(event.position) - thumb_start,
                            });
                        });
                        cx.notify(entity.entity_id());
                    }
                });

                let update_paged_drag =
                    move |app: &mut ArgusApp,
                          pointer: gpui::Pixels,
                          drag: LogScrollbarDrag,
                          released: bool| {
                        let Some(range) = paged_range else { return };
                        let Some(state) = app.log_tab_view_state_mut(tab_id) else {
                            return;
                        };
                        let target = range.drag_target(
                            metrics,
                            pointer,
                            viewport_start,
                            thumb_start,
                            drag.cursor_offset,
                        );
                        let offset = match axis {
                            LogScrollbarAxis::Vertical => &mut state.paged_scroll.top_px,
                            LogScrollbarAxis::Horizontal => &mut state.paged_scroll.left_px,
                        };
                        let changed = *offset != target;
                        *offset = target;
                        if released {
                            state.paged_viewport.end_drag();
                        }
                        if changed {
                            app.clear_line_marker_jump_cache(tab_id);
                        }
                    };

                window.on_mouse_event({
                    let entity = entity.clone();
                    move |event: &MouseUpEvent, phase, _, cx| {
                        if !phase.bubble() || event.button != MouseButton::Left {
                            return;
                        }
                        let handled = entity.update(cx, |app, _| {
                            let Some(drag) = app
                                .log_scrollbar_drag
                                .filter(|drag| drag.tab_id == tab_id && drag.axis == axis)
                            else {
                                return false;
                            };
                            // 最后一次移动事件可能被合并，先交付松手位置再结束拖动。
                            update_paged_drag(app, pointer_on_axis(event.position), drag, true);
                            app.log_scrollbar_drag = None;
                            true
                        });
                        if handled {
                            cx.stop_propagation();
                            cx.notify(entity.entity_id());
                        }
                    }
                });

                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if !phase.bubble() || !event.dragging() {
                        return;
                    }
                    let handled = entity.update(cx, |app, _| {
                        let Some(drag) = app.log_scrollbar_drag else {
                            return false;
                        };
                        if drag.tab_id != tab_id || drag.axis != axis {
                            return false;
                        }
                        let pointer = pointer_on_axis(event.position);
                        if paged_range.is_some() {
                            update_paged_drag(app, pointer, drag, false);
                        } else {
                            let movable =
                                (metrics.track_length - metrics.thumb_length).max(px(1.0));
                            let thumb_start = (pointer - viewport_start - drag.cursor_offset)
                                .clamp(metrics.track_start, metrics.track_start + movable);
                            let ratio = (thumb_start - metrics.track_start) / movable;
                            let scroll = metrics.max_scroll * ratio;
                            app.clear_line_marker_jump_cache(tab_id);
                            let current = scroll_handle.offset();
                            match axis {
                                LogScrollbarAxis::Vertical => {
                                    scroll_handle.set_offset(point(current.x, -scroll));
                                }
                                LogScrollbarAxis::Horizontal => {
                                    scroll_handle.set_offset(point(-scroll, current.y));
                                }
                            }
                        }
                        true
                    });
                    if handled {
                        cx.stop_propagation();
                        cx.notify(entity.entity_id());
                    }
                });
            },
        )
        .size_full(),
    );
    with_scrollbar_visibility(thumb, "log-content", 0.38).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 轨道留出横向行号栏，滑块在轨道内恰好可移动 400 像素。
    fn horizontal_track() -> LogScrollbarMetrics {
        let viewport = 400.0
            + 64.0
            + LOG_SCROLLBAR_PADDING
            + LOG_SCROLLBAR_WIDTH
            + LOG_SCROLLBAR_EDGE_INSET
            + LOG_SCROLLBAR_MIN_THUMB;
        scrollbar_metrics(px(viewport), px(2_000_000_000.0), px(0.0), true, px(64.0)).unwrap()
    }

    #[test]
    fn release_uses_latest_pointer_and_preserves_document_precision() {
        let metrics = horizontal_track();
        let range = PagedScrollRange {
            current: 0.0,
            maximum: 2_000_000_003.5,
        };
        let viewport = px(310.25);
        let thumb = viewport + metrics.track_start;
        let grip = px(12.5);
        let target = |movement| {
            range.drag_target(metrics, thumb + grip + px(movement), viewport, thumb, grip)
        };
        assert_eq!(target(100.0), range.maximum / 4.0);
        assert_eq!(target(300.0), range.maximum * 0.75);
        assert_eq!(target(400.0), range.maximum);
        assert_eq!(target(520.0), range.maximum);
        assert_eq!(target(-50.0), 0.0);
    }

    #[test]
    fn stationary_pointer_preserves_exact_position_after_layout_rounding() {
        let range = PagedScrollRange {
            current: 1_000_000_013.75,
            maximum: 2_000_000_003.5,
        };
        let metrics = horizontal_track();
        let viewport = px(310.25);
        let thumb = viewport + metrics.track_start + px(200.0);
        let pointer = thumb + px(10.4);
        let grip = pointer - thumb;
        assert_eq!(
            range.drag_target(metrics, pointer, viewport, thumb, grip),
            range.current
        );
    }

    #[test]
    fn immovable_thumb_keeps_position_even_when_released_off_track() {
        let range = PagedScrollRange {
            current: 50.0,
            maximum: 1_000.0,
        };
        let metrics = scrollbar_metrics(px(20.0), px(1020.0), px(50.0), false, px(0.0)).unwrap();
        assert_eq!(metrics.track_length, metrics.thumb_length);
        assert_eq!(
            range.drag_target(metrics, px(90.0), px(0.0), metrics.thumb_start, px(2.0)),
            range.current
        );
    }
}
