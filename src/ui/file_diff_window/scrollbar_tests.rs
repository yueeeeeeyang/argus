//! 通过真实 GPUI 鼠标和滚轮事件验证长文件对比的虚拟滚动范围。

use super::*;
use crate::config::ConfigManager;
use crate::config::paths::isolated_test_dir;
use gpui::{
    Bounds, Modifiers, ScrollDelta, ScrollWheelEvent, TestAppContext, VisualTestContext, point,
    size,
};

/// 保留主应用以维持主题订阅，左右采用相同文本避免差异计算干扰滚动范围。
fn diff_window(
    cx: &mut TestAppContext,
    content: String,
) -> (
    Entity<ArgusApp>,
    Entity<FileDiffWindow>,
    &mut VisualTestContext,
) {
    let app = cx.new(|_| {
        ArgusApp::new_with_config_manager(ConfigManager::new(
            isolated_test_dir("diff-scroll-range").join("settings.toml"),
        ))
    });
    let theme = cx.read(|cx| app.read(cx).theme.clone());
    let app_for_window = app.clone();
    let (view, cx) = cx.add_window_view(move |_, cx| {
        FileDiffWindow::new(
            app_for_window,
            theme,
            "long.txt".into(),
            "r7".into(),
            "HEAD".into(),
            FilePreviewContent::Text {
                content: content.clone(),
                truncated: false,
            },
            FilePreviewContent::Text {
                content,
                truncated: false,
            },
            cx,
        )
    });
    cx.simulate_resize(size(px(1280.0), px(760.0)));
    draw_frame(cx);
    (app, view, cx)
}

/// 直接绘制而不改变宽度，避免测试自身清空虚拟列表的已测量行缓存。
fn draw_frame(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear();
    });
    cx.run_until_parked();
}

fn hover_body(cx: &mut VisualTestContext) -> Bounds<Pixels> {
    let body = cx
        .debug_bounds("file-diff-scroll")
        .expect("对比正文应有滚动视口");
    cx.simulate_mouse_move(body.center(), None, Modifiers::default());
    draw_frame(cx);
    body
}

/// 指针越过轨道端点，验证拖拽映射会准确钳制到全文顶端或末尾。
fn drag_to_edge(cx: &mut VisualTestContext, bottom: bool) {
    let body = hover_body(cx);
    let thumb = cx
        .debug_bounds("file-diff-scrollbar")
        .expect("长文件应显示滑块");
    assert!(
        thumb.top() >= body.top() && thumb.bottom() <= body.bottom(),
        "滑块应位于视口内，滑块={thumb:?}，视口={body:?}"
    );
    let target = point(
        thumb.center().x,
        if bottom { body.bottom() } else { body.top() },
    );
    cx.simulate_mouse_down(thumb.center(), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::default());
    draw_frame(cx);
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
    draw_frame(cx);
}

fn logical_offset(view: &Entity<FileDiffWindow>, cx: &mut VisualTestContext) -> (usize, f32) {
    view.read_with(cx, |view, _| {
        let top = view.list_state.logical_scroll_top();
        (top.item_ix, f32::from(top.offset_in_item))
    })
}

fn assert_last_row_visible(view: &Entity<FileDiffWindow>, cx: &mut VisualTestContext) {
    view.read_with(cx, |view, _| {
        let viewport = view.list_state.viewport_bounds();
        let last = view
            .list_state
            .bounds_for_item(view.rows.len() - 1)
            .expect("拖到底必须布局全文最后一行");
        assert!(
            last.bottom() <= viewport.bottom() + px(0.5),
            "最后一行应完整位于视口内"
        );
        assert!(
            last.bottom() >= viewport.bottom() - px(0.5),
            "底部不应残留可继续滚动的内容"
        );
    });
}

#[gpui::test]
fn long_diff_scrollbar_reaches_real_end_without_measuring_all_rows(cx: &mut TestAppContext) {
    let content = (0..FILE_DIFF_MAX_ROWS)
        .map(|index| format!("line {index:05}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (_app, view, cx) = diff_window(cx, content);
    let body = hover_body(cx);
    view.read_with(cx, |view, _| {
        assert_eq!(view.rows.len(), FILE_DIFF_MAX_ROWS);
        assert!(
            view.list_state
                .bounds_for_item(FILE_DIFF_MAX_ROWS / 2)
                .is_none(),
            "初始化仍应保持虚拟化，不可全量测量两万行"
        );
        assert!(
            view.list_state
                .bounds_for_item(FILE_DIFF_MAX_ROWS - 1)
                .is_none()
        );
    });
    let thumb = cx.debug_bounds("file-diff-scrollbar").unwrap();
    assert!(
        thumb.size.height <= px(33.0),
        "两万行文件应按完整范围计算滑块，而非只计入首屏已测量行"
    );
    assert!(thumb.top() < body.top() + px(8.0));

    drag_to_edge(cx, true);
    assert_last_row_visible(&view, cx);
    let bottom = logical_offset(&view, cx);
    let thumb = cx.debug_bounds("file-diff-scrollbar").unwrap();
    assert!(thumb.bottom() >= body.bottom() - px(8.0));
    cx.simulate_event(ScrollWheelEvent {
        position: body.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-800.0))),
        ..Default::default()
    });
    draw_frame(cx);
    assert_eq!(
        logical_offset(&view, cx),
        bottom,
        "滑块到底后继续向下滚轮不能再移动内容"
    );

    drag_to_edge(cx, false);
    assert_eq!(logical_offset(&view, cx), (0, 0.0));
}

#[gpui::test]
fn diff_scrollbar_still_reaches_end_after_width_invalidates_row_measurements(
    cx: &mut TestAppContext,
) {
    let content = (0..600)
        .map(|index| format!("{index:03} {}", "长行内容 ".repeat(index % 15 + 1)))
        .collect::<Vec<_>>()
        .join("\n");
    let (_app, view, cx) = diff_window(cx, content);
    drag_to_edge(cx, true);
    assert_last_row_visible(&view, cx);
    drag_to_edge(cx, false);
    cx.simulate_resize(size(px(920.0), px(620.0)));
    draw_frame(cx);
    hover_body(cx);
    view.read_with(cx, |view, _| {
        assert!(
            view.list_state
                .bounds_for_item(view.rows.len() - 1)
                .is_none(),
            "改变宽度后尾部仍应保持未测量，不能依赖之前的缓存通过测试"
        );
    });
    drag_to_edge(cx, true);
    assert_last_row_visible(&view, cx);
    let bottom = logical_offset(&view, cx);
    let body = cx.debug_bounds("file-diff-scroll").unwrap();
    cx.simulate_event(ScrollWheelEvent {
        position: body.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-800.0))),
        ..Default::default()
    });
    draw_frame(cx);
    assert_eq!(logical_offset(&view, cx), bottom);
}

#[gpui::test]
fn short_diff_has_no_vertical_scrollbar(cx: &mut TestAppContext) {
    let (_app, view, cx) = diff_window(cx, "只有一行".into());
    hover_body(cx);
    assert!(cx.debug_bounds("file-diff-scrollbar").is_none());
    assert_eq!(logical_offset(&view, cx), (0, 0.0));
}

#[gpui::test]
fn diff_windows_keep_hover_and_drag_state_separate(cx: &mut TestAppContext) {
    let content = (0..500)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (_first_app, first, first_cx) = diff_window(cx, content.clone());
    let mut first_cx = first_cx.clone();
    let first_body = hover_body(&mut first_cx);
    let first_thumb = first_cx.debug_bounds("file-diff-scrollbar").unwrap();
    first_cx.simulate_mouse_down(
        first_thumb.center(),
        MouseButton::Left,
        Modifiers::default(),
    );

    let (_second_app, second, second_cx) = diff_window(cx, content);
    draw_frame(second_cx);
    assert!(
        second_cx.debug_bounds("file-diff-scrollbar").is_none(),
        "另一窗口不能继承正在拖拽窗口的悬停状态"
    );
    drag_to_edge(second_cx, true);
    assert_last_row_visible(&second, second_cx);
    assert_eq!(logical_offset(&first, &mut first_cx), (0, 0.0));

    let end = point(first_thumb.center().x, first_body.bottom());
    first_cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
    first_cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    draw_frame(&mut first_cx);
    assert_last_row_visible(&first, &mut first_cx);
}
