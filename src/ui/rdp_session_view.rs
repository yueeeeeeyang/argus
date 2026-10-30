//! 文件职责：渲染 RDP 远程桌面标签页、连接状态和键鼠输入交互。
//! 创建日期：2026-10-29
//! 修改日期：2026-10-29
//! 作者：Argus 开发团队
//! 主要功能：按 Contain 比例展示远端桌面帧，并把焦点、键盘和鼠标事件转发给 RDP 会话。

use gpui::{
    AnyElement, Context, CursorStyle, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ScrollWheelEvent, StyledImage, Window,
    div, img, prelude::*, px, rgb,
};

use crate::app::ArgusApp;
use crate::remote::rdp::RdpSessionStatus;
use crate::theme::AppTheme;
use crate::ui::components::connection_lost::render_connection_lost_panel;
use crate::ui::components::loading_spinner::render_loading_spinner;

/// 渲染 RDP 远程桌面标签页。
pub(crate) fn render(
    app: &ArgusApp,
    session_id: usize,
    _window: &mut Window,
    cx: &mut Context<ArgusApp>,
) -> AnyElement {
    let theme = app.theme.clone();
    let Some(session) = app.rdp_sessions.get(&session_id) else {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(theme.content))
            .text_color(rgb(theme.foreground_muted))
            .child("RDP 会话不存在")
            .into_any_element();
    };
    if session.status == RdpSessionStatus::AwaitingCertificate {
        return div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .text_color(rgb(theme.foreground))
            .child("等待确认 RDP 服务器证书")
            .child(
                div()
                    .id("rdp-session-show-certificate")
                    .debug_selector(|| "rdp-session-show-certificate".into())
                    .px_4()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(theme.border))
                    .cursor_pointer()
                    .child("查看证书")
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.open_rdp_certificate_prompt(session_id);
                        cx.notify();
                    })),
            )
            .into_any_element();
    }
    if matches!(
        session.status,
        RdpSessionStatus::Disconnected | RdpSessionStatus::Failed
    ) {
        let status_label = if session.status == RdpSessionStatus::Disconnected {
            "RDP 连接已断开"
        } else {
            "RDP 连接失败"
        };
        return render_connection_lost_panel(
            "rdp-session-connection-lost",
            status_label,
            session.message.clone(),
            &theme,
            cx.listener(move |app, _, _, cx| {
                app.reconnect_rdp_session(session_id, cx);
                cx.notify();
            }),
        )
        .into_any_element();
    }

    let focus_handle = app
        .input_focus_handles
        .as_ref()
        .map(|handles| handles.rdp.clone());
    let session_debug_id = session.id;
    let viewport_handle = session.viewport_scroll.clone();
    let image = session.image.clone();
    let placeholder = session.image.is_none().then(|| {
        session
            .message
            .clone()
            .unwrap_or_else(|| "正在等待远端桌面画面...".to_string())
    });
    div()
        .id("rdp-session-view")
        .debug_selector(move || format!("rdp-session-view-{session_debug_id}"))
        .size_full()
        .relative()
        .flex()
        .flex_col()
        .bg(rgb(0x000000))
        .text_color(rgb(theme.foreground))
        .when_some(focus_handle, |this, focus_handle| {
            this.track_focus(&focus_handle)
        })
        .focusable()
        .track_scroll(&viewport_handle)
        .cursor(CursorStyle::Arrow)
        .on_click(cx.listener(move |app, _, window, cx| {
            if let Some(handles) = app.input_focus_handles.as_ref() {
                handles.rdp.focus(window);
            }
            cx.stop_propagation();
            cx.notify();
        }))
        .on_key_down(cx.listener(move |app, event: &KeyDownEvent, _, cx| {
            cx.stop_propagation();
            app.handle_rdp_key_down(session_id, &event.keystroke);
        }))
        .on_key_up(cx.listener(move |app, event: &KeyUpEvent, _, cx| {
            cx.stop_propagation();
            app.handle_rdp_key_up(session_id, &event.keystroke);
        }))
        .on_modifiers_changed(
            cx.listener(move |app, event: &ModifiersChangedEvent, _, cx| {
                cx.stop_propagation();
                app.handle_rdp_modifiers_changed(session_id, event.modifiers, event.capslock.on);
            }),
        )
        .on_mouse_move(cx.listener(move |app, event: &MouseMoveEvent, _, _| {
            app.handle_rdp_mouse_move(session_id, event.position, event.modifiers);
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if let Some(handles) = app.input_focus_handles.as_ref() {
                    handles.rdp.focus(window);
                }
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Left,
                    true,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if let Some(handles) = app.input_focus_handles.as_ref() {
                    handles.rdp.focus(window);
                }
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Right,
                    true,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if let Some(handles) = app.input_focus_handles.as_ref() {
                    handles.rdp.focus(window);
                }
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Middle,
                    true,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |app, event: &MouseUpEvent, _, cx| {
                cx.stop_propagation();
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Left,
                    false,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_up(
            MouseButton::Right,
            cx.listener(move |app, event: &MouseUpEvent, _, cx| {
                cx.stop_propagation();
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Right,
                    false,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_up(
            MouseButton::Middle,
            cx.listener(move |app, event: &MouseUpEvent, _, cx| {
                cx.stop_propagation();
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Middle,
                    false,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |app, event: &MouseUpEvent, _, cx| {
                cx.stop_propagation();
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Left,
                    false,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_up_out(
            MouseButton::Right,
            cx.listener(move |app, event: &MouseUpEvent, _, cx| {
                cx.stop_propagation();
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Right,
                    false,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_mouse_up_out(
            MouseButton::Middle,
            cx.listener(move |app, event: &MouseUpEvent, _, cx| {
                cx.stop_propagation();
                app.handle_rdp_mouse_button(
                    session_id,
                    MouseButton::Middle,
                    false,
                    event.position,
                    event.modifiers,
                );
            }),
        )
        .on_scroll_wheel(cx.listener(move |app, event: &ScrollWheelEvent, _, cx| {
            cx.stop_propagation();
            app.handle_rdp_scroll(session_id, event);
        }))
        .child(
            div()
                .size_full()
                .relative()
                .when_some(image, |this, image| {
                    this.child(img(image).size_full().object_fit(ObjectFit::Contain))
                })
                .when_some(placeholder, |this, text| {
                    this.child(render_placeholder(session_id, text, &theme))
                }),
        )
        .into_any_element()
}

/// 渲染连接中或等待首帧时的占位层。
fn render_placeholder(session_id: usize, text: String, theme: &AppTheme) -> AnyElement {
    div()
        .id("rdp-session-placeholder")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .bg(rgb(theme.content))
        .text_size(px(12.0))
        .text_color(rgb(theme.foreground_muted))
        .child(render_loading_spinner(
            ("rdp-session-loading", session_id),
            theme.foreground_muted,
            16.0,
        ))
        .child(text)
        .into_any_element()
}
