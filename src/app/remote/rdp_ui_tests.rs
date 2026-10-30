//! RDP 标签的图像回收与真实 GPUI 输入生命周期回归，不连接外部服务器。

use super::*;
use crate::config::ConfigManager;
use crate::config::paths::{isolated_test_dir, temporary_test_dir};
use crate::remote::connection::RdpLinkConfig;
use crate::remote::rdp::{RdpInputHandle, RdpInputReceiver};
use crate::remote::rdp_certificate::{RdpCertificateFailure, RdpCertificatePrompt};
use gpui::{AppContext as _, KeyDownEvent, VisualTestContext, size};

fn test_app() -> ArgusApp {
    ArgusApp::new_with_config_manager(ConfigManager::new(
        isolated_test_dir("rdp-ui").join("settings.toml"),
    ))
}

fn insert_session(app: &mut ArgusApp, session_id: usize) -> RdpInputReceiver {
    let link_id = app
        .config
        .connections
        .add_rdp_link(
            None,
            &format!("测试桌面 {session_id}"),
            RdpLinkConfig {
                host: "rdp.example.test".into(),
                username: "reader".into(),
                password: uuid::Uuid::new_v4().to_string(),
                ..Default::default()
            },
        )
        .unwrap();
    let link = app.config.connections.link(link_id).unwrap();
    let (input, receiver) = RdpInputHandle::test_channel();
    let mut session = RdpSessionState::for_test(session_id, link, input);
    assert!(session.apply_frame(16, 9, vec![255; 16 * 9 * 4]));
    app.rdp_sessions.insert(session_id, session);
    app.next_rdp_session_id = app.next_rdp_session_id.max(session_id + 1);
    app.create_rdp_tab_for_session(session_id);
    app.workspace = Workspace::Connections;
    receiver
}

fn take_commands(receiver: &mut RdpInputReceiver) -> Vec<RdpInputCommand> {
    let mut commands = Vec::new();
    while let Ok(command) = receiver.try_recv() {
        commands.push(command);
    }
    commands
}

fn focus_desktop(cx: &mut VisualTestContext) {
    cx.simulate_resize(size(px(1200.0), px(800.0)));
    let desktop = cx.debug_bounds("rdp-session-view-1").unwrap();
    cx.simulate_click(desktop.center(), Modifiers::default());
}

fn press_down(cx: &mut VisualTestContext, receiver: &mut RdpInputReceiver) {
    take_commands(receiver);
    cx.simulate_event(KeyDownEvent {
        keystroke: Keystroke::parse("down").unwrap(),
        is_held: false,
    });
    assert!(
        take_commands(receiver)
            .iter()
            .any(|command| matches!(command,
        RdpInputCommand::KeyDown { key, .. } if key == "down"))
    );
}

#[test]
fn all_manual_close_paths_queue_the_last_desktop_image() {
    for close_kind in 0..4 {
        let mut app = test_app();
        let _first_receiver = insert_session(&mut app, 1);
        let _second_receiver = insert_session(&mut app, 2);
        let first_image = app.rdp_sessions[&1].image.as_ref().unwrap().id;
        let second_image = app.rdp_sessions[&2].image.as_ref().unwrap().id;
        let first_tab = app
            .tabs
            .iter()
            .find(|tab| matches!(tab.kind, TabKind::RdpSession { session_id: 1 }))
            .unwrap()
            .id;
        match close_kind {
            0 => app.close_tab(first_tab),
            1 => app.close_rdp_sessions_for_link(app.rdp_sessions[&1].link_id),
            2 => app.close_all_tabs(),
            3 => {
                let second_tab = app.active_tab_id.unwrap();
                app.close_other_tabs(second_tab);
            }
            _ => unreachable!(),
        }
        assert!(!app.rdp_sessions.contains_key(&1));
        assert!(
            app.pending_rdp_image_drops
                .iter()
                .any(|image| image.id == first_image)
        );
        if close_kind == 2 {
            assert!(
                app.pending_rdp_image_drops
                    .iter()
                    .any(|image| image.id == second_image)
            );
        } else {
            assert!(app.rdp_sessions.contains_key(&2));
        }
    }
}

#[gpui::test]
fn final_image_cleanup_is_drained_by_the_current_window(cx: &mut gpui::TestAppContext) {
    let (app, cx) = cx.add_window_view(|_, _| test_app());
    let _receiver = app.update(cx, |app, cx| {
        let receiver = insert_session(app, 1);
        cx.notify();
        receiver
    });
    focus_desktop(cx);
    app.update(cx, |app, cx| {
        app.close_all_tabs();
        assert_eq!(app.pending_rdp_image_drops.len(), 1);
        cx.notify();
    });
    cx.simulate_resize(size(px(1201.0), px(800.0)));
    app.update(cx, |app, _| assert!(app.pending_rdp_image_drops.is_empty()));
}

#[gpui::test]
fn pure_modifier_changes_reach_the_remote_session(cx: &mut gpui::TestAppContext) {
    let (app, cx) = cx.add_window_view(|_, _| test_app());
    let mut receiver = app.update(cx, |app, cx| {
        let receiver = insert_session(app, 1);
        cx.notify();
        receiver
    });
    focus_desktop(cx);
    take_commands(&mut receiver);
    let modifiers = Modifiers {
        control: true,
        alt: true,
        shift: true,
        platform: true,
        ..Default::default()
    };
    cx.simulate_modifiers_change(modifiers);
    assert!(take_commands(&mut receiver).iter().any(|command| matches!(command,
        RdpInputCommand::ModifiersChanged { modifiers, .. } if modifiers.control && modifiers.alt && modifiers.shift && modifiers.platform)));
    cx.simulate_modifiers_change(Modifiers::default());
    assert!(take_commands(&mut receiver).iter().any(|command| matches!(command,
        RdpInputCommand::ModifiersChanged { modifiers, .. } if *modifiers == RdpKeyModifiers::default())));
    cx.simulate_capslock_change(true);
    assert!(take_commands(&mut receiver).iter().any(|command| matches!(
        command,
        RdpInputCommand::ModifiersChanged {
            caps_lock: true,
            ..
        }
    )));
}

fn certificate_prompt() -> RdpCertificatePrompt {
    RdpCertificatePrompt {
        request_id: uuid::Uuid::new_v4().to_string(),
        host: "rdp.example.test".into(),
        port: 3389,
        fingerprint: format!("SHA256:{}", "ab".repeat(32)),
        subject: "CN=rdp.example.test".into(),
        issuer: "CN=测试签发机构".into(),
        subject_alt_names: vec!["rdp.example.test".into()],
        not_before: "2026-01-01 00:00:00 UTC".into(),
        not_after: "2027-01-01 00:00:00 UTC".into(),
        failures: vec![RdpCertificateFailure::UnknownIssuer],
        previous_fingerprint: None,
    }
}

fn current_certificate(app: &ArgusApp) -> ConnectionRdpCertificatePromptState {
    let Some(ConnectionDialogState::RdpCertificate(displayed)) = &app.connection_dialog else {
        panic!("应显示 RDP 证书确认框");
    };
    displayed.clone()
}

#[gpui::test]
fn certificate_requires_explicit_approval_and_escape_rejects(cx: &mut gpui::TestAppContext) {
    let (app, cx) = cx.add_window_view(|_, _| test_app());
    let _receiver = app.update(cx, |app, cx| {
        let receiver = insert_session(app, 1);
        app.apply_rdp_event(
            RdpSessionEvent::CertificateRequired {
                session_id: 1,
                prompt: Box::new(certificate_prompt()),
            },
            cx,
        );
        cx.notify();
        receiver
    });
    cx.simulate_resize(size(px(1200.0), px(800.0)));
    cx.simulate_keystrokes("enter");
    app.update(cx, |app, _| {
        assert_eq!(
            app.rdp_sessions[&1].status,
            RdpSessionStatus::AwaitingCertificate
        );
        assert!(app.rdp_sessions[&1].pending_certificate.is_some());
    });
    cx.simulate_keystrokes("escape");
    app.update(cx, |app, _| {
        assert_eq!(app.rdp_sessions[&1].status, RdpSessionStatus::Failed);
        assert!(app.rdp_sessions[&1].pending_certificate.is_none());
        assert!(app.connection_dialog.is_none());
    });
}

#[gpui::test]
fn certificate_save_failure_retains_prompt_without_starting_a_worker(
    cx: &mut gpui::TestAppContext,
) {
    let app = cx.new(|_| test_app());
    app.update(cx, |app, cx| {
        let _receiver = insert_session(app, 1);
        app.apply_rdp_event(
            RdpSessionEvent::CertificateRequired {
                session_id: 1,
                prompt: Box::new(certificate_prompt()),
            },
            cx,
        );
        let blocked = temporary_test_dir("rdp-certificate-save-failure");
        let settings = blocked.path().join("settings.toml");
        std::fs::create_dir(&settings).unwrap();
        app.config_manager = ConfigManager::new(settings);
        let next_session_id = app.next_rdp_session_id;
        let displayed = current_certificate(app);
        app.respond_rdp_certificate_prompt(
            &displayed,
            RdpCertificateDecision::TrustPermanently,
            cx,
        );
        assert_eq!(app.next_rdp_session_id, next_session_id);
        assert_eq!(
            app.rdp_sessions[&1].status,
            RdpSessionStatus::AwaitingCertificate
        );
        assert!(
            current_certificate(app)
                .error_message
                .unwrap()
                .contains("保存失败")
        );
        let link = app
            .config
            .connections
            .link(app.rdp_sessions[&1].link_id)
            .unwrap();
        assert!(link.rdp_config().unwrap().trusted_certificate.is_none());
    });
}

#[gpui::test]
fn certificate_approval_preserves_tab_and_uses_a_new_session_id(cx: &mut gpui::TestAppContext) {
    let app = cx.new(|_| test_app());
    for decision in [
        RdpCertificateDecision::TrustOnce,
        RdpCertificateDecision::TrustPermanently,
    ] {
        app.update(cx, |app, cx| {
            app.close_all_tabs();
            let session_id = app.next_rdp_session_id;
            let _receiver = insert_session(app, session_id);
            let TabKind::RdpSession { session_id } = app.active_tab_kind() else {
                unreachable!()
            };
            let tab_id = app.active_tab_id;
            let link_id = app.rdp_sessions[&session_id].link_id;
            // 仅使用本机保留端口；批准后立即取消 worker，不访问真实 RDP 服务器。
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut config = app
                .config
                .connections
                .link(link_id)
                .unwrap()
                .rdp_config()
                .unwrap()
                .clone();
            config.host = "127.0.0.1".into();
            config.port = port;
            app.config
                .connections
                .update_rdp_link(link_id, &format!("本机测试桌面 {session_id}"), config)
                .unwrap();
            let mut prompt = certificate_prompt();
            prompt.host = "127.0.0.1".into();
            prompt.port = port;
            app.apply_rdp_event(
                RdpSessionEvent::CertificateRequired {
                    session_id,
                    prompt: Box::new(prompt),
                },
                cx,
            );
            app.respond_rdp_certificate_prompt(&current_certificate(app), decision, cx);
            assert_eq!(app.active_tab_id, tab_id);
            let TabKind::RdpSession {
                session_id: new_session_id,
            } = app.active_tab_kind()
            else {
                unreachable!()
            };
            assert_ne!(new_session_id, session_id);
            assert!(!app.rdp_sessions.contains_key(&session_id));
            let expected_saved = decision == RdpCertificateDecision::TrustPermanently;
            assert_eq!(
                app.config
                    .connections
                    .link(link_id)
                    .unwrap()
                    .rdp_config()
                    .unwrap()
                    .trusted_certificate
                    .is_some(),
                expected_saved
            );
            if expected_saved {
                assert!(
                    app.config_manager
                        .load()
                        .connections
                        .link(link_id)
                        .unwrap()
                        .rdp_config()
                        .unwrap()
                        .trusted_certificate
                        .is_some()
                );
            }
            app.apply_rdp_event(
                RdpSessionEvent::Failed {
                    session_id,
                    message: "旧连接失败".into(),
                },
                cx,
            );
            assert_eq!(
                app.rdp_sessions[&new_session_id].status,
                RdpSessionStatus::Connecting
            );
            app.close_all_tabs();
        });
    }
}

#[gpui::test]
fn terminal_events_clear_certificate_and_late_frames_cannot_reactivate(
    cx: &mut gpui::TestAppContext,
) {
    let app = cx.new(|_| test_app());
    app.update(cx, |app, cx| {
        let _receiver = insert_session(app, 1);
        app.apply_rdp_event(
            RdpSessionEvent::CertificateRequired {
                session_id: 1,
                prompt: Box::new(certificate_prompt()),
            },
            cx,
        );
        for event in [
            RdpSessionEvent::Frame {
                session_id: 1,
                width: 16,
                height: 9,
                bgra: vec![255; 16 * 9 * 4],
            },
            RdpSessionEvent::Connected { session_id: 1 },
        ] {
            app.apply_rdp_event(event, cx);
            assert_eq!(
                app.rdp_sessions[&1].status,
                RdpSessionStatus::AwaitingCertificate
            );
            assert!(app.rdp_sessions[&1].image.is_none());
            assert!(app.rdp_sessions[&1].pending_certificate.is_some());
        }
        app.apply_rdp_event(
            RdpSessionEvent::Failed {
                session_id: 1,
                message: "连接已失败".into(),
            },
            cx,
        );
        assert!(app.connection_dialog.is_none());
        assert!(app.rdp_sessions[&1].pending_certificate.is_none());
        app.apply_rdp_event(
            RdpSessionEvent::Frame {
                session_id: 1,
                width: 16,
                height: 9,
                bgra: vec![255; 16 * 9 * 4],
            },
            cx,
        );
        assert_eq!(app.rdp_sessions[&1].status, RdpSessionStatus::Failed);
        assert!(app.rdp_sessions[&1].image.is_none());
    });
}

#[test]
fn failed_restart_releases_old_input_and_image_while_preserving_tab() {
    let mut app = test_app();
    let receiver = insert_session(&mut app, 1);
    let tab_id = app.active_tab_id;
    let image_id = app.rdp_sessions[&1].image.as_ref().unwrap().id;
    app.finish_rdp_session(1, RdpSessionStatus::Failed, "新 worker 启动失败".into());
    assert_eq!(app.active_tab_id, tab_id);
    assert!(app.rdp_sessions[&1].input.is_none());
    assert!(app.rdp_sessions[&1].worker_guard.is_none());
    assert!(app.rdp_sessions[&1].frame_size.is_none());
    assert!(
        app.pending_rdp_image_drops
            .iter()
            .any(|image| image.id == image_id)
    );
    assert!(matches!(
        receiver.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
    ));
}

#[gpui::test]
fn losing_focus_or_window_activation_releases_held_input(cx: &mut gpui::TestAppContext) {
    let (app, cx) = cx.add_window_view(|_, _| test_app());
    let mut receiver = app.update(cx, |app, cx| {
        let receiver = insert_session(app, 1);
        cx.notify();
        receiver
    });
    focus_desktop(cx);
    press_down(cx, &mut receiver);
    cx.update(|window, cx| {
        app.read(cx)
            .input_focus_handles
            .as_ref()
            .unwrap()
            .root
            .focus(window)
    });
    cx.simulate_resize(size(px(1201.0), px(800.0)));
    assert!(
        take_commands(&mut receiver)
            .iter()
            .any(|command| matches!(command, RdpInputCommand::ReleaseAll))
    );
    focus_desktop(cx);
    press_down(cx, &mut receiver);
    // 测试窗口的点击只派发输入，不会像原生窗口那样激活平台窗口。
    cx.update(|window, _| window.activate_window());
    cx.deactivate_window();
    assert!(
        take_commands(&mut receiver)
            .iter()
            .any(|command| matches!(command, RdpInputCommand::ReleaseAll))
    );
}

#[gpui::test]
fn creating_another_tab_releases_previous_input_without_activate_tab(
    cx: &mut gpui::TestAppContext,
) {
    let (app, cx) = cx.add_window_view(|_, _| test_app());
    let mut receiver = app.update(cx, |app, cx| {
        let receiver = insert_session(app, 1);
        cx.notify();
        receiver
    });
    focus_desktop(cx);
    press_down(cx, &mut receiver);
    let _second_receiver = app.update(cx, |app, cx| {
        let receiver = insert_session(app, 2);
        cx.notify();
        receiver
    });
    cx.simulate_resize(size(px(1201.0), px(800.0)));
    assert!(
        take_commands(&mut receiver)
            .iter()
            .any(|command| matches!(command, RdpInputCommand::ReleaseAll))
    );
    app.update(cx, |app, _| {
        assert_eq!(app.rdp_input_subscriptions.len(), 2)
    });
}
