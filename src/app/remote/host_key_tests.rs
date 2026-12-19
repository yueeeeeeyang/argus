//! 主机指纹更新回归：重新添加链接、持久化、显式批准及失败后的原指纹保留。

use super::*;
use crate::config::ConfigManager;
use crate::config::paths::{isolated_test_dir, temporary_test_dir};
use crate::remote::connection::SshLinkConfig;
use crate::remote::remote_file::{RemoteFileBackend, RemoteFileSessionState};
use crate::remote::terminal::TerminalSessionState;
use std::sync::mpsc;

fn test_app() -> ArgusApp {
    ArgusApp::new_with_config_manager(ConfigManager::new(
        isolated_test_dir("host-key-ui").join("settings.toml"),
    ))
}

fn insert_link(app: &mut ArgusApp) -> usize {
    app.config
        .connections
        .add_ssh_link(
            None,
            "测试 SSH",
            SshLinkConfig {
                host: "ssh.example.test".into(),
                username: "tester".into(),
                private_key_path: Some("/test/identity".into()),
                ..Default::default()
            },
        )
        .unwrap()
}

fn prepare_prompt(
    app: &mut ArgusApp,
    link_id: usize,
    is_file: bool,
) -> (
    mpsc::Receiver<TerminalCommand>,
    mpsc::Receiver<RemoteFileCommand>,
) {
    let link = app.config.connections.link(link_id).unwrap().clone();
    let pending = PendingHostKey {
        host: "ssh.example.test".into(),
        port: 22,
        fingerprint: "SHA256:new".into(),
        previous_fingerprint: app
            .config
            .connections
            .trusted_fingerprint("ssh.example.test", 22)
            .map(str::to_owned),
    };
    let (terminal_sender, terminal_receiver) = mpsc::channel();
    let (file_sender, file_receiver) = mpsc::channel();
    let owner = if is_file {
        let mut session =
            RemoteFileSessionState::connecting(1, &link, RemoteFileBackend::Sftp, file_sender);
        session.status = RemoteFileStatus::AwaitingHostKey;
        session.pending_host_key = Some(pending.clone());
        app.remote_file_sessions.insert(1, session);
        HostKeyPromptOwner::RemoteFile { session_id: 1 }
    } else {
        let mut session = TerminalSessionState::connecting(1, &link, terminal_sender);
        session.status = TerminalStatus::AwaitingHostKey;
        session.pending_host_key = Some(pending.clone());
        app.terminal_sessions.insert(1, session);
        HostKeyPromptOwner::Terminal { session_id: 1 }
    };
    app.connection_dialog = Some(ConnectionDialogState::ConfirmHostKey(
        ConnectionHostKeyPromptState {
            session_id: 1,
            owner,
            link_id,
            host: pending.host,
            port: pending.port,
            fingerprint: pending.fingerprint,
            previous_fingerprint: pending.previous_fingerprint,
            error_message: None,
        },
    ));
    (terminal_receiver, file_receiver)
}

fn current_prompt(app: &ArgusApp) -> ConnectionHostKeyPromptState {
    let Some(ConnectionDialogState::ConfirmHostKey(prompt)) = &app.connection_dialog else {
        panic!("应保留主机指纹确认弹窗");
    };
    prompt.clone()
}

fn assert_fingerprint(app: &ArgusApp, expected: &str) {
    assert_eq!(
        app.config
            .connections
            .trusted_fingerprint("ssh.example.test", 22),
        Some(expected)
    );
    assert_eq!(
        app.config_manager
            .load()
            .connections
            .trusted_fingerprint("ssh.example.test", 22),
        Some(expected)
    );
}

#[test]
fn host_key_update_after_readding_link_requires_click_and_survives_reload() {
    for is_file in [false, true] {
        for previous in [None, Some("SHA256:old")] {
            let mut app = test_app();
            let old_link = insert_link(&mut app);
            if let Some(previous) = previous {
                app.config
                    .connections
                    .trust_host_key("ssh.example.test", 22, previous);
            }
            app.config.connections.delete_node(old_link).unwrap();
            let link_id = insert_link(&mut app);
            let (terminal, file) = prepare_prompt(&mut app, link_id, is_file);
            assert_eq!(
                current_prompt(&app).previous_fingerprint.as_deref(),
                previous
            );
            app.submit_connection_dialog();
            assert!(terminal.try_recv().is_err());
            assert!(file.try_recv().is_err());
            app.confirm_connection_host_key_prompt(current_prompt(&app));
            if is_file {
                assert!(matches!(
                    file.try_recv().unwrap(),
                    RemoteFileCommand::TrustHostKey
                ));
                assert_eq!(
                    app.remote_file_sessions[&1].status,
                    RemoteFileStatus::Connecting
                );
                assert!(app.remote_file_sessions[&1].pending_host_key.is_none());
            } else {
                assert!(matches!(
                    terminal.try_recv().unwrap(),
                    TerminalCommand::TrustHostKey
                ));
                assert_eq!(app.terminal_sessions[&1].status, TerminalStatus::Connecting);
                assert!(app.terminal_sessions[&1].pending_host_key.is_none());
            }
            assert_fingerprint(&app, "SHA256:new");
            assert_eq!(app.config.connections.trusted_hosts.len(), 1);
            assert!(app.connection_dialog.is_none());
        }
    }
}

#[test]
fn host_key_rejection_preserves_original_trust() {
    for is_file in [false, true] {
        let mut app = test_app();
        let link_id = insert_link(&mut app);
        app.config
            .connections
            .trust_host_key("ssh.example.test", 22, "SHA256:old");
        app.config_manager.save(&app.config).unwrap();
        let (terminal, file) = prepare_prompt(&mut app, link_id, is_file);
        app.close_connection_dialog();
        if is_file {
            assert!(matches!(
                file.try_recv().unwrap(),
                RemoteFileCommand::RejectHostKey
            ));
        } else {
            assert!(matches!(
                terminal.try_recv().unwrap(),
                TerminalCommand::RejectHostKey
            ));
        }
        assert_fingerprint(&app, "SHA256:old");
        assert!(app.connection_dialog.is_none());
    }
}

#[test]
fn host_key_save_failure_leaves_worker_blocked_and_allows_retry() {
    for is_file in [false, true] {
        let mut app = test_app();
        let link_id = insert_link(&mut app);
        app.config
            .connections
            .trust_host_key("ssh.example.test", 22, "SHA256:old");
        let (terminal, file) = prepare_prompt(&mut app, link_id, is_file);
        let directory = temporary_test_dir("host-key-save-failure");
        let path = directory.path().join("settings.toml");
        std::fs::create_dir(&path).unwrap();
        app.config_manager = ConfigManager::new(path.clone());
        app.confirm_connection_host_key_prompt(current_prompt(&app));
        assert!(
            current_prompt(&app)
                .error_message
                .unwrap()
                .contains("保存失败")
        );
        assert_eq!(
            app.config
                .connections
                .trusted_fingerprint("ssh.example.test", 22),
            Some("SHA256:old")
        );
        assert!(terminal.try_recv().is_err());
        assert!(file.try_recv().is_err());
        std::fs::remove_dir(path).unwrap();
        app.confirm_connection_host_key_prompt(current_prompt(&app));
        assert_fingerprint(&app, "SHA256:new");
    }
}

#[test]
fn host_key_worker_exit_rolls_back_trust() {
    for is_file in [false, true] {
        let mut app = test_app();
        let link_id = insert_link(&mut app);
        app.config
            .connections
            .trust_host_key("ssh.example.test", 22, "SHA256:old");
        drop(prepare_prompt(&mut app, link_id, is_file));
        app.confirm_connection_host_key_prompt(current_prompt(&app));
        assert!(
            current_prompt(&app)
                .error_message
                .unwrap()
                .contains("未生效")
        );
        assert_fingerprint(&app, "SHA256:old");
    }
}

#[test]
fn host_key_stale_dialog_and_concurrent_changes_cannot_overwrite_trust() {
    for is_file in [false, true] {
        let mut app = test_app();
        let link_id = insert_link(&mut app);
        app.config
            .connections
            .trust_host_key("ssh.example.test", 22, "SHA256:old");
        let (terminal, file) = prepare_prompt(&mut app, link_id, is_file);
        let mut stale = current_prompt(&app);
        stale.fingerprint = "SHA256:stale".into();
        app.confirm_connection_host_key_prompt(stale);
        assert!(terminal.try_recv().is_err());
        assert!(file.try_recv().is_err());
        app.config
            .connections
            .trust_host_key("ssh.example.test", 22, "SHA256:other");
        app.config_manager.save(&app.config).unwrap();
        app.confirm_connection_host_key_prompt(current_prompt(&app));
        assert!(
            current_prompt(&app)
                .error_message
                .unwrap()
                .contains("其他会话")
        );
        assert_fingerprint(&app, "SHA256:other");
        assert!(terminal.try_recv().is_err());
        assert!(file.try_recv().is_err());
    }
}

#[test]
fn host_key_prompts_queue_terminal_and_sftp_without_overwriting_each_other() {
    let mut app = test_app();
    let link_id = insert_link(&mut app);
    app.config
        .connections
        .trust_host_key("ssh.example.test", 22, "SHA256:old");
    let (terminal, _) = prepare_prompt(&mut app, link_id, false);
    let terminal_prompt = current_prompt(&app);
    let (_, file) = prepare_prompt(&mut app, link_id, true);
    let file_pending = app.remote_file_sessions[&1]
        .pending_host_key
        .clone()
        .unwrap();
    app.connection_dialog = Some(ConnectionDialogState::ConfirmHostKey(
        terminal_prompt.clone(),
    ));
    app.open_remote_file_host_key_prompt(1, link_id, file_pending);
    assert_eq!(current_prompt(&app), terminal_prompt);
    app.confirm_connection_host_key_prompt(terminal_prompt.clone());
    assert!(matches!(
        terminal.try_recv().unwrap(),
        TerminalCommand::TrustHostKey
    ));
    let file_prompt = current_prompt(&app);
    assert_eq!(
        file_prompt.owner,
        HostKeyPromptOwner::RemoteFile { session_id: 1 }
    );
    app.reject_connection_host_key_prompt(terminal_prompt);
    assert_eq!(current_prompt(&app), file_prompt);
    app.confirm_connection_host_key_prompt(file_prompt);
    assert!(matches!(
        file.try_recv().unwrap(),
        RemoteFileCommand::TrustHostKey
    ));
    assert_fingerprint(&app, "SHA256:new");
    assert!(app.connection_dialog.is_none());
}

#[gpui::test]
fn host_key_changed_dialog_keeps_fingerprints_error_and_confirmation_visible(
    cx: &mut gpui::TestAppContext,
) {
    let (app, cx) = cx.add_window_view(|_, _| test_app());
    let (terminal, _) = app.update(cx, |app, cx| {
        let link_id = insert_link(app);
        app.config
            .connections
            .trust_host_key("ssh.example.test", 22, "SHA256:old");
        let receivers = prepare_prompt(app, link_id, false);
        app.report_host_key_prompt_error("主机指纹保存失败，请重试".into());
        cx.notify();
        receivers
    });
    cx.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(900.0)));
    let shell = cx
        .debug_bounds("connection-host-key-dialog-container-shell")
        .unwrap();
    let previous = cx.debug_bounds("connection-host-key-previous").unwrap();
    let new = cx.debug_bounds("connection-host-key-new").unwrap();
    let error = cx.debug_bounds("connection-host-key-error").unwrap();
    let confirm = cx.debug_bounds("connection-host-key-confirm").unwrap();
    assert!(previous.top() >= shell.top());
    assert!(previous.bottom() <= new.top());
    assert!(new.bottom() <= error.top());
    assert!(error.bottom() <= confirm.top());
    assert!(confirm.bottom() < shell.bottom());
    cx.simulate_click(confirm.center(), gpui::Modifiers::default());
    assert!(matches!(
        terminal.try_recv().unwrap(),
        TerminalCommand::TrustHostKey
    ));
    app.update(cx, |app, _| {
        assert!(app.connection_dialog.is_none());
        assert_fingerprint(app, "SHA256:new");
    });
}
