//! SSH 原生输入回归：覆盖文本提交、候选态、按键分流与连接生命周期。

use std::sync::mpsc::{self, Receiver};

use gpui::{Keystroke, Modifiers, TestAppContext, VisualTestContext};

use super::*;
use crate::app::ArgusTab;
use crate::config::{ConfigManager, paths::isolated_test_dir};
use crate::remote::connection::SshLinkConfig;
use crate::remote::terminal::TerminalCommand;

/// 创建没有真实网络连接的终端视图，并聚焦正文以安装原生输入处理器。
fn setup(
    cx: &mut TestAppContext,
) -> (
    Entity<ArgusApp>,
    &mut VisualTestContext,
    Receiver<TerminalCommand>,
) {
    let (app, cx) = cx.add_window_view(|_, _| {
        ArgusApp::new_with_config_manager(ConfigManager::new(
            isolated_test_dir("terminal-ime").join("settings.toml"),
        ))
    });
    let receiver = app.update(cx, |app, cx| {
        let link_id = app
            .config
            .connections
            .add_ssh_link(
                None,
                "输入法测试",
                SshLinkConfig {
                    host: "localhost".into(),
                    port: 22,
                    username: "tester".into(),
                    credential_id: None,
                    password: String::new(),
                    private_key_path: Some("/test/identity".into()),
                    private_key_passphrase: None,
                },
            )
            .expect("应创建测试链接");
        let (sender, receiver) = mpsc::channel();
        let mut session = TerminalSessionState::connecting(
            7,
            app.config.connections.link(link_id).unwrap(),
            sender,
        );
        session.status = TerminalStatus::Connected;
        session.process_output(b"\x1b[?2004h\x1b[3;5H");
        app.terminal_sessions.insert(7, session);
        app.tabs = vec![ArgusTab {
            id: 4,
            title: "输入法测试".into(),
            kind: TabKind::SshTerminal { session_id: 7 },
        }];
        app.active_tab_id = Some(4);
        cx.notify();
        receiver
    });
    cx.simulate_resize(size(px(1200.0), px(800.0)));
    let bounds = cx
        .debug_bounds("ssh-terminal-body")
        .expect("应显示终端正文");
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.simulate_resize(size(px(1201.0), px(800.0)));
    (app, cx, receiver)
}

/// 构造同一连接的原生回调对象，用于直接模拟系统候选态事件。
fn handler(app: &Entity<ArgusApp>, cx: &mut VisualTestContext) -> TerminalInputHandler {
    let body = cx.debug_bounds("ssh-terminal-body").unwrap();
    cx.update(|window, cx| {
        let session = &app.read(cx).terminal_sessions[&7];
        let snapshot = session.screen_snapshot();
        let metrics = terminal_metrics(window);
        TerminalInputHandler {
            app: app.clone(),
            session_id: 7,
            generation: session.composition.generation,
            bounds: Bounds::new(
                body.origin
                    + point(
                        px(TERMINAL_HORIZONTAL_PADDING)
                            + metrics.cell_width * snapshot.cursor_col as f32,
                        px(TERMINAL_VERTICAL_PADDING)
                            + metrics.line_height * snapshot.cursor_row as f32,
                    ),
                size(px(400.0), metrics.line_height),
            ),
        }
    })
}

fn drain(receiver: &Receiver<TerminalCommand>) -> Vec<u8> {
    receiver
        .try_iter()
        .filter_map(|command| match command {
            TerminalCommand::Input(bytes) => Some(bytes),
            _ => None,
        })
        .flatten()
        .collect()
}

#[gpui::test]
fn native_terminal_typing_sends_utf8_once_and_preserves_controls(cx: &mut TestAppContext) {
    let (app, cx, receiver) = setup(cx);
    cx.simulate_input("echo 中文🙂");
    assert_eq!(drain(&receiver), "echo 中文🙂".as_bytes());
    cx.simulate_keystrokes("enter up ctrl-a backspace");
    assert_eq!(drain(&receiver), b"\r\x1b[A\x01\x7f");
    app.update(cx, |app, cx| {
        app.config.terminal.option_as_meta = true;
        assert!(app.handle_terminal_key(
            &Keystroke {
                key: "b".into(),
                key_char: Some("∫".into()),
                modifiers: Modifiers {
                    alt: true,
                    ..Default::default()
                }
            },
            cx
        ));
        app.config.terminal.option_as_meta = false;
        assert!(!app.handle_terminal_key(
            &Keystroke {
                key: "e".into(),
                key_char: Some("é".into()),
                modifiers: Modifiers {
                    alt: true,
                    ..Default::default()
                }
            },
            cx
        ));
    });
    assert_eq!(drain(&receiver), b"\x1bb");
}

#[gpui::test]
fn native_terminal_composition_is_local_until_commit(cx: &mut TestAppContext) {
    let (app, cx, receiver) = setup(cx);
    let mut input = handler(&app, cx);
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "zhong", Some(5..5), window, cx);
        assert_eq!(input.marked_text_range(window, cx), Some(0..5));
        input.replace_and_mark_text_in_range(None, "中🙂文", Some(1..3), window, cx);
        assert_eq!(
            input.selected_text_range(false, window, cx).unwrap().range,
            1..3
        );
        let mut adjusted = None;
        assert_eq!(
            input
                .text_for_range(1..3, &mut adjusted, window, cx)
                .as_deref(),
            Some("🙂")
        );
        assert_eq!(adjusted, Some(1..3));
        assert!(!input.apple_press_and_hold_enabled());
        let bounds = input.bounds_for_range(0..0, window, cx).unwrap();
        assert_eq!(bounds.origin, input.bounds.origin);
        let emoji = input.bounds_for_range(1..3, window, cx).unwrap();
        assert!(emoji.left() > bounds.left());
        assert!(emoji.size.width > px(0.0));
        assert_eq!(
            input.character_index_for_point(emoji.origin, window, cx),
            Some(1)
        );
    });
    assert!(
        drain(&receiver).is_empty(),
        "候选拼音和选字不能提前写入远端"
    );
    cx.simulate_resize(size(px(1202.0), px(800.0)));
    app.update(cx, |app, _| {
        assert_eq!(
            app.terminal_sessions[&7].composition.text, "中🙂文",
            "重绘应保留候选态"
        );
    });
    assert!(cx.debug_bounds("ssh-terminal-composition").is_some());
    app.update(cx, |app, cx| {
        for key in ["enter", "backspace", "escape", "left", "space"] {
            assert!(!app.handle_terminal_key(&Keystroke::parse(key).unwrap(), cx));
        }
    });
    assert!(drain(&receiver).is_empty());
    cx.update(|window, cx| {
        input.replace_text_in_range(None, "中文🙂", window, cx);
        assert_eq!(input.marked_text_range(window, cx), None);
        assert_eq!(
            input.selected_text_range(false, window, cx).unwrap().range,
            0..0
        );
        input.unmark_text(window, cx);
        input.replace_text_in_range(None, "！", window, cx);
    });
    assert_eq!(
        drain(&receiver),
        "中文🙂！".as_bytes(),
        "输入法提交不应带括号粘贴序列或重复拼音"
    );
}

#[gpui::test]
fn native_terminal_cancellation_and_lifecycle_reject_stale_input(cx: &mut TestAppContext) {
    let (app, cx, receiver) = setup(cx);
    let mut input = handler(&app, cx);
    cx.update(|window, cx| {
        input.replace_and_mark_text_in_range(None, "quxiao", None, window, cx);
        input.unmark_text(window, cx);
        assert_eq!(input.marked_text_range(window, cx), None);
        input.replace_and_mark_text_in_range(None, "shijiao", None, window, cx);
        app.read(cx)
            .input_focus_handles
            .as_ref()
            .unwrap()
            .root
            .focus(window);
        input.replace_text_in_range(None, "失焦", window, cx);
        app.update(cx, |app, _| {
            app.clear_inactive_terminal_compositions(window)
        });
        app.read(cx)
            .input_focus_handles
            .as_ref()
            .unwrap()
            .terminal
            .focus(window);
        input.replace_text_in_range(None, "旧候选", window, cx);
    });
    assert!(drain(&receiver).is_empty());
    let mut input = handler(&app, cx);
    cx.update(|window, cx| {
        app.update(cx, |app, _| app.active_tab_id = None);
        input.replace_text_in_range(None, "旧标签", window, cx);
        app.update(cx, |app, _| {
            app.active_tab_id = Some(4);
            app.terminal_sessions.get_mut(&7).unwrap().status = TerminalStatus::Disconnected;
        });
        input.replace_text_in_range(None, "已断线", window, cx);
    });
    assert!(drain(&receiver).is_empty());
    let new_receiver = app.update(cx, |app, _| {
        let link_id = app.terminal_sessions[&7].link_id;
        let (sender, receiver) = mpsc::channel();
        let mut session = TerminalSessionState::connecting(
            7,
            app.config.connections.link(link_id).unwrap(),
            sender,
        );
        session.status = TerminalStatus::Connected;
        app.terminal_sessions.insert(7, session);
        receiver
    });
    cx.update(|window, cx| input.replace_text_in_range(None, "重连前候选", window, cx));
    assert!(drain(&new_receiver).is_empty());
    let mut input = handler(&app, cx);
    cx.update(|window, cx| input.replace_text_in_range(None, "新连接", window, cx));
    assert_eq!(drain(&new_receiver), "新连接".as_bytes());
}
