//! 传输界面回归：字节进度可见、失败与新操作清理快照、重连隔离旧事件。

use super::*;
use crate::config::{ConfigManager, paths::isolated_test_dir};
use crate::remote::connection::SshLinkConfig;
use crate::remote::transfer::{FileTransferProgress, TransferDirection};

fn test_app() -> ArgusApp {
    ArgusApp::new_with_config_manager(ConfigManager::new(
        isolated_test_dir("file-transfer-ui").join("settings.toml"),
    ))
}

fn insert_session(app: &mut ArgusApp) -> std::sync::mpsc::Receiver<RemoteFileCommand> {
    let link_id = app
        .config
        .connections
        .add_ssh_link(
            None,
            "测试传输",
            SshLinkConfig {
                host: "ssh.example.test".into(),
                username: "tester".into(),
                private_key_path: Some("/test/identity".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let link = app.config.connections.link(link_id).unwrap().clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut session = RemoteFileSessionState::connecting(1, &link, RemoteFileBackend::Sftp, sender);
    session.status = RemoteFileStatus::Transferring;
    app.remote_file_sessions.insert(1, session);
    receiver
}

fn progress() -> FileTransferProgress {
    FileTransferProgress {
        direction: TransferDirection::Upload,
        file_name: "测试文件.log".into(),
        file_index: 2,
        file_count: 3,
        transferred_bytes: 512,
        total_bytes: Some(1024),
        bytes_per_second: 256.0,
        is_complete: false,
    }
}

#[gpui::test]
fn file_transfer_progress_is_visible_and_cleared_after_failure_or_success(
    cx: &mut gpui::TestAppContext,
) {
    let (app, cx) = cx.add_window_view(|_, _| test_app());
    let _receiver = app.update(cx, |app, cx| {
        let receiver = insert_session(app);
        app.workspace = Workspace::Connections;
        app.tabs.push(ArgusTab {
            id: 1,
            title: "SFTP".into(),
            kind: TabKind::RemoteFileManager { session_id: 1 },
        });
        app.active_tab_id = Some(1);
        app.apply_remote_file_event(
            RemoteFileEvent::FileTransferProgress {
                session_id: 1,
                progress: progress(),
            },
            cx,
        );
        cx.notify();
        receiver
    });
    cx.simulate_resize(gpui::size(px(1400.0), px(900.0)));
    let panel = cx
        .debug_bounds("remote-file-transfer-progress")
        .expect("传输中必须展示字节进度和速度面板");
    assert!(panel.size.height > px(28.0));
    let list_height = cx
        .debug_bounds("remote-file-list-container")
        .unwrap()
        .size
        .height;
    app.update(cx, |app, cx| {
        let current = app.remote_file_sessions[&1]
            .transfer_progress
            .as_ref()
            .unwrap();
        assert_eq!(current.fraction(), Some(0.5));
        assert_eq!(current.bytes_per_second, 256.0);
        for event in [
            RemoteFileEvent::OperationFailed {
                session_id: 1,
                message: "传输失败".into(),
            },
            RemoteFileEvent::OperationSucceeded {
                session_id: 1,
                message: "传输完成".into(),
            },
        ] {
            app.apply_remote_file_event(
                RemoteFileEvent::FileTransferProgress {
                    session_id: 1,
                    progress: progress(),
                },
                cx,
            );
            app.apply_remote_file_event(event, cx);
            assert!(app.remote_file_sessions[&1].transfer_progress.is_none());
            assert_eq!(
                app.remote_file_sessions[&1].status,
                RemoteFileStatus::Connected
            );
        }
        cx.notify();
    });
    cx.simulate_resize(gpui::size(px(1401.0), px(900.0)));
    // GPUI 的 debug_bounds 保留复用帧中的旧 selector；用列表收回的真实高度验证面板移除。
    assert_eq!(
        cx.debug_bounds("remote-file-list-container")
            .unwrap()
            .size
            .height,
        list_height + panel.size.height
    );
}

#[gpui::test]
fn file_transfer_rejects_old_worker_updates_and_clears_previous_task(
    cx: &mut gpui::TestAppContext,
) {
    let app = cx.new(|_| test_app());
    app.update(cx, |app, cx| {
        let receiver = insert_session(app);
        let generation = app.remote_file_sessions[&1].worker_generation;
        assert!(!app.apply_remote_file_event_for_generation(
            1,
            uuid::Uuid::new_v4(),
            RemoteFileEvent::FileTransferProgress {
                session_id: 1,
                progress: progress(),
            },
            cx
        ));
        assert!(app.remote_file_sessions[&1].transfer_progress.is_none());
        assert!(app.apply_remote_file_event_for_generation(
            1,
            generation,
            RemoteFileEvent::FileTransferProgress {
                session_id: 1,
                progress: progress(),
            },
            cx
        ));
        app.remote_file_sessions.get_mut(&1).unwrap().status = RemoteFileStatus::Connected;
        app.download_remote_file(1, "/test.log".into(), PathBuf::from("/test/download.log"));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            RemoteFileCommand::DownloadFile { .. }
        ));
        assert!(app.remote_file_sessions[&1].transfer_progress.is_none());
    });
}
