//! 用真实变高列表验证行内比例与拖拽映射，避免依赖测试平台的字体换行实现。

use super::*;
use crate::app::ArgusApp;
use crate::config::{ConfigManager, paths::isolated_test_dir};
use gpui::{
    Entity, ListAlignment, Modifiers, Render, TestAppContext, VisualTestContext, list, size,
};

struct VariableListView {
    theme: AppTheme,
    list: ListState,
    interaction: ListScrollbarState,
    heights: Rc<Vec<f32>>,
}

impl Render for VariableListView {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let heights = self.heights.clone();
        div()
            .id("variable-list-area")
            .relative()
            .w(px(300.0))
            .h(px(120.0))
            .on_hover(self.interaction.hover_handler())
            .child(
                list(self.list.clone(), move |index, _, _| {
                    div().w_full().h(px(heights[index])).into_any_element()
                })
                .size_full(),
            )
            .children(render_list_vertical_scrollbar(
                self.list.clone(),
                self.interaction.clone(),
                "variable-list-thumb",
                &self.theme,
            ))
    }
}

fn create_list(
    cx: &mut TestAppContext,
    heights: Vec<f32>,
) -> (Entity<VariableListView>, &mut VisualTestContext) {
    let app = cx.new(|_| {
        ArgusApp::new_with_config_manager(ConfigManager::new(
            isolated_test_dir("variable-list-scrollbar").join("settings.toml"),
        ))
    });
    let theme = cx.read(|cx| app.read(cx).theme.clone());
    let (view, cx) = cx.add_window_view(move |_, _| VariableListView {
        theme,
        list: ListState::new(heights.len(), ListAlignment::Top, px(400.0)),
        interaction: ListScrollbarState::default(),
        heights: Rc::new(heights),
    });
    cx.simulate_resize(size(px(500.0), px(400.0)));
    cx.simulate_mouse_move(point(px(150.0), px(60.0)), None, Modifiers::default());
    draw_frame(cx);
    (view, cx)
}

fn draw_frame(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear();
    });
    cx.run_until_parked();
}

#[gpui::test]
fn one_wrapped_row_scrolls_with_fractional_position(cx: &mut TestAppContext) {
    let (view, cx) = create_list(cx, vec![2000.0]);
    view.update(cx, |view, cx| {
        let geometry = list_scrollbar_metrics(&view.list).unwrap();
        assert!((geometry.logical_max - 0.94).abs() < 0.000001);
        scroll_list_to_position(&view.list, geometry.logical_max, px(0.5));
        cx.notify();
    });
    draw_frame(cx);
    view.read_with(cx, |view, _| {
        let offset = view.list.logical_scroll_top();
        assert_eq!(offset.item_ix, 0);
        assert!((offset.offset_in_item - px(940.0)).abs() < px(0.1));
        assert!(list_scrollbar_metrics(&view.list).is_some());
    });
}

#[gpui::test]
fn huge_last_row_keeps_fractional_range_at_large_indices(cx: &mut TestAppContext) {
    let mut heights = vec![20.0; 20_000];
    heights[19_999] = 1_000_000.0;
    let (view, cx) = create_list(cx, heights);
    view.update(cx, |view, cx| {
        view.list.scroll_to(ListOffset {
            item_ix: 19_999,
            offset_in_item: px(999_000.0),
        });
        cx.notify();
    });
    draw_frame(cx);
    view.read_with(cx, |view, _| {
        let geometry = list_scrollbar_metrics(&view.list).expect("超长末行的小数范围不能丢失为零");
        assert!(geometry.logical_start < geometry.logical_max);
        let last = view.list.bounds_for_item(19_999).unwrap();
        assert!(last.bottom() > view.list.viewport_bounds().bottom());
    });
    assert!(cx.debug_bounds("variable-list-thumb").is_some());
}

#[gpui::test]
fn drag_mapping_stays_fixed_when_entering_a_tall_row(cx: &mut TestAppContext) {
    let mut heights = vec![20.0; 80];
    heights[10] = 2000.0;
    let (view, cx) = create_list(cx, heights);
    let thumb = cx.debug_bounds("variable-list-thumb").unwrap();
    let geometry = view.read_with(cx, |view, _| list_scrollbar_metrics(&view.list).unwrap());
    let ratio = (10.5 / geometry.logical_max) as f32;
    let target = point(
        thumb.center().x,
        thumb.center().y + (geometry.metrics.track_length - geometry.metrics.thumb_length) * ratio,
    );
    cx.simulate_mouse_down(thumb.center(), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::default());
    draw_frame(cx);
    let first = view.read_with(cx, |view, _| view.list.logical_scroll_top());
    assert_eq!(first.item_ix, 10);
    assert!(first.offset_in_item > px(500.0));
    cx.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::default());
    draw_frame(cx);
    let next = view.read_with(cx, |view, _| view.list.logical_scroll_top());
    assert_eq!(next.item_ix, first.item_ix);
    assert!((next.offset_in_item - first.offset_in_item).abs() < px(0.1));
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
    view.read_with(cx, |view, _| {
        assert!(view.interaction.drag_offset.get().is_none());
        assert!(view.interaction.drag_geometry.borrow().is_none());
    });
}
