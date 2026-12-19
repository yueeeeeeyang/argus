//! 通过 GPUI 主窗口验证分页阅读器在连续远跳期间不会交付空白或行号错位的画面。

use super::*;
use crate::config::paths::temporary_test_dir;
use crate::log_io::log_file_reader::{LARGE_LOG_THRESHOLD_BYTES, LogDocument};
use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext};
use std::io::{BufWriter, Write};
use tokio_util::sync::CancellationToken;

/// 强制绘制一帧但不推进测试执行器，确保后一次拖动能发生在前次预取完成之前。
fn draw_frame(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear();
    });
}

/// 校验真正用于渲染的视口，允许暂时保留上一个完整画面。返回本帧正文首行。
fn displayed_first_line(app: &ArgusApp, tab_id: usize) -> usize {
    let state = app.log_tab_view_state(tab_id).unwrap();
    let height = state.paged_viewport_handle.bounds().size.height;
    assert!(height > px(0.0), "分页阅读器应已完成布局");
    let viewport = &state.paged_viewport;
    assert_eq!(viewport.failure(), None);
    let frame = viewport.displayed().expect("远跳期间仍应有正文");
    assert_eq!(frame.viewport_size.height, height, "应已按实测视口绘制");
    assert_eq!(app.current_visible_first_log_line(tab_id), frame.rows.start);
    let required_rows = (f32::from(height) / LOG_VIEWER_ROW_HEIGHT).ceil() as usize;
    assert!(frame.rows.len() >= required_rows, "正文应覆盖整个视口");
    for number in frame.rows.clone() {
        let line = viewport.displayed_line(number).expect("正文中不能有占位行");
        assert!(
            line.text.starts_with(&format!("row-{number} ")),
            "行号 {} 与显示正文不匹配",
            number + 1
        );
    }
    frame.rows.start
}

#[gpui::test]
fn rapid_scrollbar_jumps_keep_complete_rows_until_latest_viewport_arrives(cx: &mut TestAppContext) {
    let dir = temporary_test_dir("paged-drag");
    let path = dir.path().join("drag.log");
    // 让每一行都走超长行切片，避免短行缓存掩盖预取未完成时的空白。
    let padding = "x".repeat(64 * 1024);
    let mut output = BufWriter::new(std::fs::File::create(&path).unwrap());
    for number in 0..512 {
        writeln!(output, "row-{number} {padding}").unwrap();
    }
    output.flush().unwrap();
    drop(output);
    assert!(path.metadata().unwrap().len() > LARGE_LOG_THRESHOLD_BYTES);

    let (app, cx) = cx.add_window_view(|_, _| {
        ArgusApp::new_with_config_manager(ConfigManager::new(dir.path().join("settings.toml")))
    });
    cx.simulate_resize(size(px(1100.0), px(700.0)));
    let tab_id = app.update(cx, |app, cx| {
        let scan = SourceTreeScanner::scan_paths(
            vec![path],
            app.config.loader.clone(),
            CancellationToken::new(),
            None,
        )
        .unwrap();
        let source_id = scan.registry.root_ids()[0];
        assert!(app.apply_load_report(scan));
        app.select_source(source_id);
        app.request_open_log_content(source_id, cx);
        app.active_tab_id.unwrap()
    });
    cx.run_until_parked();
    draw_frame(cx);
    let (bounds, max_scroll) = app.read_with(cx, |app, _| {
        let handle = app.active_log_handle().unwrap();
        assert!(matches!(handle.document(), LogDocument::Paged(_)));
        let bounds = app
            .log_tab_view_state(tab_id)
            .unwrap()
            .paged_viewport_handle
            .bounds();
        let content_height = handle.line_count() as f64 * f64::from(LOG_VIEWER_ROW_HEIGHT);
        (bounds, content_height - f64::from(bounds.size.height))
    });
    cx.simulate_mouse_move(bounds.center(), None, Modifiers::default());
    draw_frame(cx);
    assert_eq!(
        app.read_with(cx, |app, _| displayed_first_line(app, tab_id)),
        0
    );
    // 纵向滑块贴着视口右边缘，初始位置覆盖第一行下缘。
    let thumb = point(
        bounds.right() - px(2.0),
        bounds.top() + px(LOG_VIEWER_ROW_HEIGHT),
    );
    cx.simulate_mouse_down(thumb, MouseButton::Left, Modifiers::default());
    // 先在首屏缓存内移动一行。GPUI 可能保留旧选择器的边界，需核对平移后的真实纵坐标。
    app.update(cx, |app, cx| {
        app.log_tab_view_state_mut(tab_id)
            .unwrap()
            .paged_scroll
            .top_px = f64::from(LOG_VIEWER_ROW_HEIGHT);
        cx.notify();
    });
    draw_frame(cx);
    for ratio in [0.28, 0.67, 0.39, 0.78] {
        // GPUI 的 simulate_mouse_move 每次都会跑完后台任务，连续拖动阶段直接写入滑块的目标偏移。
        app.update(cx, |app, cx| {
            let drag = app.log_scrollbar_drag.expect("应按住纵向滑块");
            assert_eq!(drag.tab_id, tab_id);
            assert_eq!(drag.axis, LogScrollbarAxis::Vertical);
            app.log_tab_view_state_mut(tab_id)
                .unwrap()
                .paged_scroll
                .top_px = ratio * max_scroll;
            cx.notify();
        });
        draw_frame(cx);
        let first = app.read_with(cx, |app, _| {
            let target = app.log_tab_view_state(tab_id).unwrap().paged_scroll.top_px;
            assert_eq!(target, ratio * max_scroll);
            displayed_first_line(app, tab_id)
        });
        assert_eq!(first, 1, "后台尚未推进，应保留上次完整的画面");
        let text = cx
            .debug_bounds("log-row-text-1-2")
            .expect("第二个可见行应绘制正文");
        assert!(text.size.width > px(0.0) && text.size.height > px(0.0));
        assert!((text.top() - bounds.top() - px(LOG_VIEWER_ROW_HEIGHT)).abs() < px(1.0));
        assert!(text.bottom() <= bounds.bottom());
    }

    // 高频输入可能合并最后一次移动，松手时必须使用释放事件中的坐标。
    let last_move = point(thumb.x, bounds.top() + bounds.size.height * 0.65);
    cx.simulate_mouse_move(last_move, Some(MouseButton::Left), Modifiers::default());
    draw_frame(cx);
    app.read_with(cx, |app, _| {
        let target = app.log_tab_view_state(tab_id).unwrap().paged_scroll.top_px;
        assert!((target / max_scroll - 0.65).abs() < 0.04);
        displayed_first_line(app, tab_id);
    });
    cx.simulate_mouse_up(
        point(thumb.x, bounds.bottom()),
        MouseButton::Left,
        Modifiers::default(),
    );
    // 先丢弃过期任务，再给最新位置的读取和绘制各一次机会，无需按真实时间等待。
    draw_frame(cx);
    app.read_with(cx, |app, _| displayed_first_line(app, tab_id));
    cx.run_until_parked();
    draw_frame(cx);
    app.read_with(cx, |app, _| {
        assert!(app.log_scrollbar_drag.is_none());
        let target = app.log_tab_view_state(tab_id).unwrap().paged_scroll.top_px;
        assert!((target - max_scroll).abs() < 1.0, "拖到底后应落在全文末尾");
        assert_eq!(
            displayed_first_line(app, tab_id),
            (target / f64::from(LOG_VIEWER_ROW_HEIGHT)).floor() as usize
        );
    });
    let last = cx
        .debug_bounds("log-row-text-1-511")
        .expect("最后一行应绘制正文");
    assert!((last.bottom() - bounds.bottom()).abs() < px(1.0));
}
