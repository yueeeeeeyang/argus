use super::*;
use crate::ui::components::scrollbar::scroll_area_hover_handler;

pub(crate) fn render_content_body(
    app: &mut ArgusApp,
    theme: &AppTheme,
    window: &mut Window,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    match app.active_tab_kind() {
        TabKind::JstackAnalysis { analysis_id } => {
            jstack_analysis_view::render(app, analysis_id, cx).into_any_element()
        }
        TabKind::RuntimeAnalysis { analysis_id } => {
            runtime_analysis_view::render(app, analysis_id, cx).into_any_element()
        }
        TabKind::SshTerminal { session_id } => {
            terminal_view::render(app, session_id, window, cx).into_any_element()
        }
        TabKind::RemoteFileManager { session_id } => {
            remote_file_manager_view::render(app, session_id, cx).into_any_element()
        }
        TabKind::RdpSession { session_id } => {
            rdp_session_view::render(app, session_id, window, cx).into_any_element()
        }
        TabKind::Assistant { session_id } => app
            .assistant_tab(session_id)
            .map(|tab| tab.into_any_element())
            .unwrap_or_else(|| {
                render_empty_state(
                    "智能助手不可用",
                    "该助手会话已经关闭，请从左侧工具栏重新打开智能助手。",
                    app,
                    theme,
                )
            }),
        TabKind::LogSource { source_id, path } => {
            let tab_id = app.active_tab().map(|tab| tab.id).unwrap_or_default();
            render_log_source_content(app, theme, tab_id, source_id, &path, cx)
        }
        TabKind::Empty
            if app.is_source_loading && app.workspace == crate::app::Workspace::LogAnalysis =>
        {
            if let Some(preview) = &app.source_preview {
                render_prefix(preview, app, theme, cx)
            } else {
                render_source_load_progress(app, theme)
            }
        }
        TabKind::Empty if app.workspace == crate::app::Workspace::Connections => {
            render_empty_state(
                "请选择远程链接",
                "左侧链接目录树中选择 SSH 链接会打开终端，RDP 链接会打开远程桌面。",
                app,
                theme,
            )
        }
        // 没有任何来源时进入欢迎态：侧栏收起、内容面板撑满窗口并给出快捷入口；
        // 已加载来源但未打开标签时只提示从目录树选择日志，不再重复展示欢迎页。
        TabKind::Empty if app.has_loaded_log_sources() => render_empty_state(
            "请选择日志",
            "从左侧目录树中选择日志文件，即可在此查看内容。",
            app,
            theme,
        ),
        TabKind::Empty => render_log_welcome(app, theme, cx),
    }
}

/// 渲染应用图标核心点阵：4×4 圆角方块，去掉图标外壳底色后直接展示内容。
///
/// 说明：点阵取自应用图标本身（尺寸、间距与点亮位置保持一致），避免在欢迎页再画
/// 一层深色圆角方块，与窗口背景叠加后显得厚重。
fn render_app_mark() -> impl IntoElement {
    /// 单个方块边长。
    const DOT_SIZE: f32 = 13.0;
    /// 方块间距。
    const DOT_GAP: f32 = 4.0;
    /// 方块圆角。
    const DOT_RADIUS: f32 = 3.0;
    /// 图标点亮色。
    const LIT_COLOR: u32 = 0x35D07F;
    /// 图标未点亮色。
    const DIM_COLOR: u32 = 0x2E3136;

    // 点亮模式与应用图标一致：第 2 行全亮，第 3 行第 3 个、第 4 行第 1 个点亮。
    let is_lit = |row: usize, column: usize| matches!((row, column), (1, _) | (2, 2) | (3, 0));

    div()
        .flex()
        .flex_col()
        .gap(px(DOT_GAP))
        .children((0..4).map(|row| {
            div().flex().gap(px(DOT_GAP)).children((0..4).map(|column| {
                div()
                    .size(px(DOT_SIZE))
                    .rounded(px(DOT_RADIUS))
                    .bg(rgb(if is_lit(row, column) {
                        LIT_COLOR
                    } else {
                        DIM_COLOR
                    }))
            }))
        }))
}

/// 渲染未打开任何日志时的欢迎面板：主操作打开日志，次操作切换到链接工作区。
fn render_log_welcome(
    app: &mut ArgusApp,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let open_sources = cx.listener(|app, _, _, cx| {
        app.request_load_sources(cx);
        cx.notify();
    });
    let open_links = cx.listener(|app, _, _, cx| {
        app.switch_workspace(crate::app::Workspace::Connections);
        cx.notify();
    });

    div()
        .debug_selector(|| "log-welcome".to_string())
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .bg(rgb(theme.content))
        .child(
            div()
                .w(px(560.0))
                .max_w_full()
                .px_6()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .text_center()
                .child(render_app_mark())
                .child(
                    div()
                        .text_size(px(18.0))
                        .text_color(rgb(theme.foreground))
                        .child("Argus"),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(theme.foreground_muted))
                        .child("打开日志文件、目录或压缩包，也可以直接拖入窗口。"),
                )
                .child(
                    div()
                        .mt_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(render_welcome_tile(
                            "log-welcome-open-sources",
                            ArgusIcon::FolderPlus,
                            "打开日志",
                            theme,
                            open_sources,
                        ))
                        .child(render_welcome_tile(
                            "log-welcome-open-links",
                            ArgusIcon::Connection,
                            "打开链接",
                            theme,
                            open_links,
                        )),
                )
                .children(app.source_load_notice.clone().map(|notice| {
                    div()
                        .mt_1()
                        .max_w_full()
                        .text_size(px(11.0))
                        .text_color(rgb(theme.warning))
                        .child(notice)
                })),
        )
        .into_any_element()
}

/// 渲染欢迎面板快捷入口：图标在上、文字在下的方形按钮。
fn render_welcome_tile(
    id: &'static str,
    icon: ArgusIcon,
    label: &'static str,
    theme: &AppTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .w(px(112.0))
        .h(px(112.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded_lg()
        .border_1()
        .border_color(rgb(theme.border))
        .bg(rgb(theme.current_line))
        .cursor_pointer()
        .hover(|this| this.opacity(0.82))
        .on_click(on_click)
        .child(render_icon(icon, theme.foreground_muted, 26.0))
        .child(
            div()
                .text_size(px(13.0))
                .text_color(rgb(theme.foreground))
                .child(label),
        )
}

/// 首屏只使用独立文本，不共享正式行号、搜索、选择或导出状态。
fn render_prefix(
    preview: &crate::log_io::preview::LogPreview,
    app: &ArgusApp,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let rows = preview.rows.clone();
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .bg(rgb(theme.content))
        .child(
            div()
                .flex_none()
                .px_3()
                .py_1()
                .text_size(px(12.))
                .text_color(rgb(theme.foreground_muted))
                .child(format!("{}  ·  开头预览，正在准备完整日志…", preview.label)),
        )
        .child(
            uniform_list(
                "log-prefix-preview",
                rows.len(),
                cx.processor(move |_, range: Range<usize>, _, _| {
                    range
                        .map(|index| {
                            div()
                                .h(px(LOG_VIEWER_ROW_HEIGHT))
                                .px_3()
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .child(log_viewer_display_text(&rows[index]).into_owned())
                        })
                        .collect()
                }),
            )
            .font_family(ARGUS_LOG_FONT_FAMILY)
            .text_size(px(app.log_content_font_size))
            .text_color(rgb(theme.foreground))
            .flex_1()
            .min_h_0(),
        )
        .into_any_element()
}

/// 渲染当前日志 tab 对应的读取状态或真实日志文本。
pub(crate) fn render_log_source_content(
    app: &mut ArgusApp,
    theme: &AppTheme,
    tab_id: usize,
    source_id: crate::loader::SourceId,
    path: &str,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    match app.log_read_state(source_id) {
        Some(LogOpenState::Ready(handle)) if !handle.is_empty() => {
            let handle = handle.clone();
            render_log_document(app, theme, tab_id, source_id, &handle, cx)
        }
        Some(LogOpenState::Ready(handle)) => render_empty_state(
            "日志为空",
            &format!("{} 已读取完成，但没有可展示的日志行。", handle.path),
            app,
            theme,
        ),
        Some(LogOpenState::Loading {
            preview: Some(prefix),
            ..
        }) => render_prefix(prefix, app, theme, cx),
        Some(LogOpenState::Loading { message, .. }) => {
            render_loading_state("正在读取日志", message, source_id, app, theme)
        }
        Some(LogOpenState::Failed { message, .. }) => {
            render_empty_state("日志读取失败", message, app, theme)
        }
        Some(LogOpenState::Idle) | None => render_empty_state(
            "等待读取日志",
            &format!("真实来源路径：{path}。请从左侧来源树选择该日志以启动读取。"),
            app,
            theme,
        ),
    }
}

/// 渲染日志文档；小文件走 uniform_list，大文件走分页窗口。
pub(crate) fn render_log_document(
    app: &mut ArgusApp,
    theme: &AppTheme,
    tab_id: usize,
    source_id: crate::loader::SourceId,
    handle: &LogReaderHandle,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let language = detect_highlight_language(&handle.label, &handle.path);
    match handle.document() {
        LogDocument::InMemory(_) => {
            render_in_memory_log(app, theme, tab_id, source_id, handle, language, cx)
        }
        LogDocument::Paged(_) => {
            render_paged_log(app, theme, tab_id, source_id, handle, language, cx)
        }
    }
}

/// 渲染小日志内存文档，使用 GPUI 虚拟列表只创建可见行元素。
pub(crate) fn render_in_memory_log(
    app: &ArgusApp,
    theme: &AppTheme,
    tab_id: usize,
    source_id: crate::loader::SourceId,
    handle: &LogReaderHandle,
    language: HighlightLanguage,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let _span = PerfSpan::new("render_paged_log");
    let Some(state) = app.log_tab_view_state(tab_id) else {
        return render_empty_state("日志视图未初始化", "请重新选择该日志。", app, theme);
    };
    let line_count = handle.line_count();
    let line_number_width = log_viewer_line_number_width(line_count);

    div()
        .id(SharedString::from(format!("log-viewer-{tab_id}")))
        .relative()
        .flex_1()
        .overflow_hidden()
        .bg(rgb(theme.content))
        .on_hover(scroll_area_hover_handler("log-content".to_string()))
        .focusable()
        .on_click(cx.listener(move |app, _, _, cx| {
            app.focus_log_text_view(tab_id);
            cx.notify();
        }))
        .on_scroll_wheel(cx.listener(move |app, _: &ScrollWheelEvent, _, cx| {
            if app.clear_line_marker_jump_cache(tab_id) {
                cx.notify();
            }
        }))
        .on_key_down(cx.listener(|app, event: &KeyDownEvent, _, cx| {
            cx.stop_propagation();
            app.handle_log_text_key(&event.keystroke, cx);
            cx.notify();
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |app, _: &MouseUpEvent, _, cx| {
                app.finish_log_text_selection(tab_id);
                cx.notify();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |app, _: &MouseUpEvent, _, cx| {
                app.finish_log_text_selection(tab_id);
                cx.notify();
            }),
        )
        .child(
            uniform_list(
                SharedString::from(format!("log-lines-{tab_id}")),
                line_count,
                cx.processor(move |app, range: Range<usize>, _window, cx| {
                    render_log_line_range(app, source_id, tab_id, range, language, cx)
                }),
            )
            .with_width_from_item(Some(0))
            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
            .size_full()
            .track_scroll(state.scroll_handle.clone()),
        )
        .children(render_in_memory_scrollbars(
            tab_id,
            state,
            line_number_width,
            theme,
            cx,
        ))
        .child(render_log_selection_autoscroll_sensor(tab_id, cx))
        .into_any_element()
}

/// 渲染拖拽选择自动滚动传感器。
///
/// 说明：GPUI 按命中测试分发鼠标事件，行元素的 `on_mouse_move` 在指针拖出可见行后
/// 不再触发，选区随之冻结。这里通过 canvas 在绘制期注册窗口级监听（与自绘滚动条同一
/// 范式），让拖拽选择越过视口顶/底边缘时仍能持续记录指针位置并驱动自动滚动。
/// canvas 不注册元素级交互、不参与命中测试，不影响行元素的鼠标事件。
fn render_log_selection_autoscroll_sensor(tab_id: usize, cx: &mut Context<ArgusApp>) -> AnyElement {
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
                        app.track_log_selection_autoscroll_pointer(
                            tab_id,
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

/// 渲染分页大日志；只读取当前视口附近的真实行。
pub(crate) fn render_paged_log(
    app: &mut ArgusApp,
    theme: &AppTheme,
    tab_id: usize,
    source_id: crate::loader::SourceId,
    handle: &LogReaderHandle,
    language: HighlightLanguage,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let Some(state) = app.log_tab_view_state(tab_id) else {
        return render_empty_state("日志视图未初始化", "请重新选择该日志。", app, theme);
    };
    let viewport_bounds = state.paged_viewport_handle.bounds();
    let viewport_height = viewport_bounds.size.height;
    let visible_rows = visible_row_capacity(viewport_height);
    let line_count = handle.line_count();
    let max_scroll_top = paged_vertical_max_scroll(line_count, viewport_height);
    let scroll_top = state.paged_scroll.top_px.clamp(0.0, max_scroll_top);
    let first_line_index = (scroll_top / LOG_VIEWER_ROW_HEIGHT as f64).floor() as usize;
    let fractional_top = (scroll_top % LOG_VIEWER_ROW_HEIGHT as f64) as f32;
    let horizontal_scroll_left = state.paged_scroll.left_px;
    let highlight_cache = state.highlight_cache.clone();
    let paged_viewport_handle = state.paged_viewport_handle.clone();
    let line_number_width = log_viewer_line_number_width(line_count);
    let (visible_char_range, horizontal_offset) = paged_visible_text_range(
        horizontal_scroll_left,
        viewport_bounds.size.width,
        line_number_width,
        app.log_content_font_size,
    );
    let visible_range = first_line_index
        ..first_line_index
            .saturating_add(visible_rows)
            .min(line_count);
    app.request_paged_log_prefetch(
        tab_id,
        handle,
        crate::app::PagedLogPrefetchRequest {
            source_id,
            generation: app
                .log_reader_generations
                .get(&source_id)
                .copied()
                .unwrap_or_default(),
            rows: visible_range,
            columns: visible_char_range,
            fractional_top,
            horizontal_offset,
            viewport_size: viewport_bounds.size,
        },
        cx,
    );
    let viewport = app
        .log_tab_view_state(tab_id)
        .expect("当前分页标签已初始化")
        .paged_viewport
        .clone();
    // 正文、行号、打点与搜索高亮必须共享同一屏坐标。滚动条独立使用最新指针目标。
    let Some(frame) = viewport.displayed() else {
        return render_empty_state(
            "正在读取日志",
            viewport.failure().unwrap_or("正在准备首屏内容…"),
            app,
            theme,
        );
    };
    let visible_range = frame.rows.clone();
    let visible_char_range = &frame.columns;
    let horizontal_offset = frame.horizontal_offset;
    let fractional_top = frame.fractional_top;
    let highlight_prefetch_lines = visible_range
        .clone()
        .filter_map(|line_number| {
            let line = viewport.line_for_highlight(line_number)?;
            let local = line.local_columns(visible_char_range);
            let visible_text = visible_log_text_from_raw(&line.text, Some(&local));
            highlight_cache
                .cached_highlight_line(line_number, language, &visible_text.text)
                .is_none()
                .then_some((line_number, visible_text.text))
        })
        .collect::<Vec<_>>();
    app.request_log_highlight_prefetch(tab_id, source_id, language, highlight_prefetch_lines, cx);

    let rows = visible_range
        .enumerate()
        .map(|(row_offset, line_number)| {
            let top = row_offset as f32 * LOG_VIEWER_ROW_HEIGHT - fractional_top;
            div()
                .absolute()
                .left(px(0.0))
                .right(px(0.0))
                .top(px(top))
                .h(px(LOG_VIEWER_ROW_HEIGHT))
                .child(render_log_line(
                    app,
                    theme,
                    tab_id,
                    line_number,
                    viewport
                        .displayed_line(line_number)
                        .expect("发布前已校验分页视口行数"),
                    language,
                    &highlight_cache,
                    None,
                    horizontal_offset,
                    px(0.0),
                    line_number_width,
                    None,
                    Some(visible_char_range.clone()),
                    true,
                    false,
                    cx,
                ))
                .into_any_element()
        })
        .collect::<Vec<_>>();

    div()
        .id(SharedString::from(format!("paged-log-viewer-{tab_id}")))
        .relative()
        .flex_1()
        .overflow_hidden()
        .bg(rgb(theme.content))
        .on_hover(scroll_area_hover_handler("log-content".to_string()))
        .focusable()
        .track_scroll(&paged_viewport_handle)
        .on_click(cx.listener(move |app, _, _, cx| {
            app.focus_log_text_view(tab_id);
            cx.notify();
        }))
        .on_scroll_wheel(cx.listener(move |app, event: &ScrollWheelEvent, _, cx| {
            cx.stop_propagation();
            app.scroll_paged_log(tab_id, source_id, event);
            cx.notify();
        }))
        .on_key_down(cx.listener(|app, event: &KeyDownEvent, _, cx| {
            cx.stop_propagation();
            app.handle_log_text_key(&event.keystroke, cx);
            cx.notify();
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |app, _: &MouseUpEvent, _, cx| {
                app.finish_log_text_selection(tab_id);
                cx.notify();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |app, _: &MouseUpEvent, _, cx| {
                app.finish_log_text_selection(tab_id);
                cx.notify();
            }),
        )
        .children(rows)
        .when_some(viewport.failure().map(str::to_owned), |view, reason| {
            view.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .text_color(rgb(theme.warning))
                    .child(reason),
            )
        })
        .children(
            app.log_tab_view_state(tab_id)
                .map(|state| render_paged_scrollbars(app, tab_id, handle, state, theme, cx))
                .unwrap_or_default(),
        )
        .child(render_log_selection_autoscroll_sensor(tab_id, cx))
        .into_any_element()
}

/// 通过当前 app 状态读取并渲染一个虚拟列表范围。
pub(crate) fn render_log_line_range(
    app: &ArgusApp,
    source_id: crate::loader::SourceId,
    tab_id: usize,
    range: Range<usize>,
    language: HighlightLanguage,
    cx: &mut Context<ArgusApp>,
) -> Vec<AnyElement> {
    let theme = app.theme.clone();
    let Some(LogOpenState::Ready(handle)) = app.log_read_state(source_id) else {
        return Vec::new();
    };
    let lines = handle
        .lines(range.start, range.end.saturating_sub(range.start))
        .unwrap_or_default();
    let line_number_width = log_viewer_line_number_width(handle.line_count());
    let row_min_width =
        estimated_log_content_width(handle, line_number_width, app.log_content_font_size);
    let Some(state) = app.log_tab_view_state(tab_id) else {
        return Vec::new();
    };
    let highlight_cache = state.highlight_cache.clone();
    // 只有跨行词法语言需要完整行状态；普通日志继续使用逐行缓存，避免额外内存。
    let document_lines = language_uses_document_state(language)
        .then(|| handle.in_memory_lines())
        .flatten();
    let line_number_offset = app
        .log_tab_view_state(tab_id)
        .map(|state| {
            let offset = state
                .scroll_handle
                .0
                .as_ref()
                .borrow()
                .base_handle
                .offset()
                .x;
            px(0.0) - offset
        })
        .unwrap_or_else(|| px(0.0));

    lines
        .into_iter()
        .map(|line| {
            render_log_line(
                app,
                &theme,
                tab_id,
                line.line_number,
                &crate::log_io::line_window::LineWindow {
                    text: line.text,
                    ..Default::default()
                },
                language,
                &highlight_cache,
                document_lines.clone(),
                px(0.0),
                line_number_offset,
                line_number_width,
                Some(row_min_width),
                None,
                true,
                true,
                cx,
            )
            .into_any_element()
        })
        .collect()
}
