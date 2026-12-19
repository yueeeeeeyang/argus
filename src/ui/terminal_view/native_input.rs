//! 将系统输入法接入 SSH 终端；候选只在本地显示，确认后才发送 UTF-8 字节。

use std::ops::Range;

use gpui::{App, Entity, InputHandler, Point, UTF16Selection, point, size};
use uuid::Uuid;

use super::*;
use crate::app::TabKind;
use crate::infra::text_selection::{
    byte_index_for_character, char_column_for_byte_index, character_range_for_utf16_range,
    slice_character_range, utf16_range_for_character_range,
};
use crate::remote::terminal_composition::TerminalComposition;

#[cfg(test)]
mod tests;

/// 在正文绘制阶段注册原生输入接口，并在远程光标处叠加本地候选文本。
pub(super) fn render(
    session: &TerminalSessionState,
    snapshot: &TerminalScreenSnapshot,
    metrics: TerminalMetrics,
    app: &ArgusApp,
    cx: &Context<ArgusApp>,
) -> impl IntoElement {
    let entity = cx.entity();
    let session_id = session.id;
    let generation = session.composition.generation;
    let focus = app
        .input_focus_handles
        .as_ref()
        .map(|handles| handles.terminal.clone());
    let origin = point(
        px(TERMINAL_HORIZONTAL_PADDING)
            + metrics.cell_width * snapshot.cursor_col.min(snapshot.cols.saturating_sub(1)) as f32,
        px(TERMINAL_VERTICAL_PADDING)
            + metrics.line_height * snapshot.cursor_row.min(snapshot.rows.saturating_sub(1)) as f32,
    );
    let text = session.composition.text.clone();
    div()
        .absolute()
        .size_full()
        .overflow_hidden()
        .when(!text.is_empty(), |this| {
            this.child(
                div()
                    .id("ssh-terminal-composition")
                    .debug_selector(|| "ssh-terminal-composition".to_string())
                    .absolute()
                    .left(origin.x)
                    .top(origin.y)
                    .font_family(ARGUS_LOG_FONT_FAMILY)
                    .text_size(px(TERMINAL_FONT_SIZE))
                    .line_height(metrics.line_height)
                    .text_color(rgb(app.theme.foreground))
                    .bg(rgb(app.theme.content))
                    .whitespace_nowrap()
                    .child(StyledText::new(text.clone()).with_highlights(vec![(
                        0..text.len(),
                        HighlightStyle {
                            underline: Some(UnderlineStyle {
                                thickness: px(1.0),
                                color: None,
                                wavy: false,
                            }),
                            ..Default::default()
                        },
                    )])),
            )
        })
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, cx| {
                    if let Some(focus) = &focus {
                        window.handle_input(
                            focus,
                            TerminalInputHandler {
                                app: entity.clone(),
                                session_id,
                                generation,
                                bounds: Bounds::new(
                                    bounds.origin + origin,
                                    size(
                                        (bounds.size.width - origin.x).max(px(1.0)),
                                        metrics.line_height,
                                    ),
                                ),
                            },
                            cx,
                        );
                    }
                },
            )
            .absolute()
            .size_full(),
        )
}

/// 输入处理器绑定连接代次；每次查询当前候选态，支持系统同一事件内多次调用。
struct TerminalInputHandler {
    app: Entity<ArgusApp>,
    session_id: usize,
    generation: Uuid,
    bounds: Bounds<Pixels>,
}

impl TerminalInputHandler {
    /// 仅当前聚焦且仍连接的原会话可以接收输入，旧标签或重连前的回调直接失效。
    fn composition<'a>(&self, window: &Window, cx: &'a App) -> Option<&'a TerminalComposition> {
        let app = self.app.read(cx);
        if app.active_tab_kind()
            != (TabKind::SshTerminal {
                session_id: self.session_id,
            })
            || !app
                .input_focus_handles
                .as_ref()
                .is_some_and(|handles| handles.terminal.is_focused(window))
        {
            return None;
        }
        let session = app.terminal_sessions.get(&self.session_id)?;
        (session.status == TerminalStatus::Connected
            && session.composition.generation == self.generation)
            .then_some(&session.composition)
    }

    /// 使用与正文相同的字体定位候选窗，UTF-16 范围先转为字符再转为字节。
    fn shaped_line(&self, text: &str, window: &Window) -> gpui::ShapedLine {
        window.text_system().shape_line(
            text.to_string().into(),
            px(TERMINAL_FONT_SIZE),
            &[TextRun {
                len: text.len(),
                font: gpui::font(ARGUS_LOG_FONT_FAMILY),
                color: window.text_style().color,
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        )
    }
}

impl InputHandler for TerminalInputHandler {
    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        let composition = self.composition(window, cx)?;
        Some(UTF16Selection {
            range: utf16_range_for_character_range(
                &composition.text,
                composition.selected_range.clone(),
            ),
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, window: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        let text = &self.composition(window, cx)?.text;
        (!text.is_empty()).then(|| 0..text.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let text = &self.composition(window, cx)?.text;
        let range = character_range_for_utf16_range(text, range);
        *adjusted_range = Some(utf16_range_for_character_range(text, range.clone()));
        Some(slice_character_range(text, range))
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.composition(window, cx).is_none() {
            return;
        }
        self.app.update(cx, |app, cx| {
            if let Some(session) = app.terminal_sessions.get_mut(&self.session_id) {
                session.composition.clear();
            }
            // 终端已提交文本由远端维护，不支持把系统替换范围应用到远端输出。
            if !text.is_empty() {
                app.send_terminal_input(self.session_id, text.as_bytes().to_vec());
            }
            cx.notify();
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.composition(window, cx).is_none() {
            return;
        }
        self.app.update(cx, |app, cx| {
            if let Some(session) = app.terminal_sessions.get_mut(&self.session_id) {
                session.composition.replace_marked(range, text, selection);
                session.clear_selection();
                session.reset_scrollback();
            }
            cx.notify();
        });
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        // 取消候选不能发送原始拼音；确认文本只能通过 replace_text_in_range 提交。
        self.replace_text_in_range(None, "", window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let text = &self.composition(window, cx)?.text;
        let range = character_range_for_utf16_range(text, range);
        let line = self.shaped_line(text, window);
        let start = line
            .x_for_index(byte_index_for_character(text, range.start))
            .min(self.bounds.size.width);
        let end = line
            .x_for_index(byte_index_for_character(text, range.end))
            .min(self.bounds.size.width);
        Some(Bounds::new(
            self.bounds.origin + point(start, px(0.0)),
            size(end - start, self.bounds.size.height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<usize> {
        let text = &self.composition(window, cx)?.text;
        let line = self.shaped_line(text, window);
        let index = line.closest_index_for_x(point.x - self.bounds.left());
        let character = char_column_for_byte_index(text, index);
        Some(utf16_range_for_character_range(text, character..character).start)
    }

    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}
