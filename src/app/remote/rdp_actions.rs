//! 文件职责：实现 RDP 远程桌面标签的创建、事件回收、键鼠输入和会话生命周期管理。
//! 创建日期：2026-10-29
//! 修改日期：2026-10-29
//! 作者：Argus 开发团队
//! 主要功能：把链接树中的 RDP 链接接入独立桌面标签，并把 GPUI 键鼠事件转换为远端输入。

use gpui::{
    Bounds, Context, Keystroke, Modifiers, MouseButton, Pixels, Point, ScrollWheelEvent, Window, px,
};

use crate::app::{
    ArgusApp, ArgusTab, ConnectionDialogState, ConnectionRdpCertificatePromptState, TabKind,
    Workspace,
};
use crate::remote::connection::{ConnectionLinkConfig, ConnectionNodeId, RdpLinkConfig};
use crate::remote::rdp::{
    RdpEventReceiver, RdpInputCommand, RdpKeyModifiers, RdpMouseButton, RdpSessionEvent,
    RdpSessionState, RdpSessionStatus, spawn_rdp_worker,
};
use crate::remote::rdp_certificate::RdpCertificateDecision;

#[cfg(test)]
#[path = "rdp_ui_tests.rs"]
mod ui_tests;

impl ArgusApp {
    /// 为指定 RDP 链接打开新的远程桌面标签；同一链接允许同时打开多个独立会话。
    pub(crate) fn open_rdp_session_from_link(
        &mut self,
        link_id: ConnectionNodeId,
        cx: &mut Context<Self>,
    ) {
        let Some(link) = self.rdp_link_with_credentials(link_id) else {
            return;
        };
        let Some(rdp) = link.rdp_config().cloned() else {
            self.placeholder_notice = "当前链接不是 RDP 链接".to_string();
            return;
        };
        let session_id = self.next_rdp_session_id;
        self.next_rdp_session_id += 1;
        let (input, event_receiver, worker_guard) = match spawn_rdp_worker(session_id, rdp) {
            Ok(worker) => worker,
            Err(error) => {
                self.placeholder_notice = format!("无法启动 RDP 会话：{error:#}");
                return;
            }
        };
        let session = RdpSessionState::connecting(session_id, &link, input, worker_guard);
        self.rdp_sessions.insert(session_id, session);
        Self::spawn_rdp_event_pump(cx, event_receiver);
        self.create_rdp_tab_for_session(session_id);
        self.workspace = Workspace::Connections;
        self.placeholder_notice = format!("正在连接 {}", link.address_label());
    }

    /// 新建和重连共用凭据回填，避免一次信任重试时丢失尚未重新加载的共用密码。
    fn rdp_link_with_credentials(
        &mut self,
        link_id: ConnectionNodeId,
    ) -> Option<ConnectionLinkConfig> {
        let Some(mut link) = self.config.connections.link(link_id).cloned() else {
            self.placeholder_notice = "未找到 RDP 链接".to_string();
            return None;
        };
        if let Some(credential_id) = link.credential_id()
            && let Some(password) = self
                .config
                .connections
                .credential(credential_id)
                .map(|credential| credential.password.clone())
                .filter(|password| !password.is_empty())
        {
            link.apply_credential_password(&password);
        }
        Some(link)
    }

    /// 消费 RDP worker 事件并回写应用状态，直到事件通道关闭。
    fn spawn_rdp_event_pump(cx: &mut Context<Self>, event_receiver: RdpEventReceiver) {
        cx.spawn(async move |view, cx| {
            while let Ok(event) = event_receiver.recv().await {
                if view
                    .update(cx, |app, cx| {
                        app.apply_rdp_event(event, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    /// 为 RDP 会话创建并激活标签页。
    fn create_rdp_tab_for_session(&mut self, session_id: usize) {
        let Some(session) = self.rdp_sessions.get(&session_id) else {
            return;
        };
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(ArgusTab {
            id: tab_id,
            title: session.title.clone(),
            kind: TabKind::RdpSession { session_id },
        });
        self.active_tab_id = Some(tab_id);
    }

    /// 应用 RDP worker 回传事件；会话已关闭时丢弃迟到事件。
    fn apply_rdp_event(&mut self, event: RdpSessionEvent, cx: &mut Context<Self>) {
        let session_id = match &event {
            RdpSessionEvent::Connected { session_id }
            | RdpSessionEvent::CertificateRequired { session_id, .. }
            | RdpSessionEvent::Frame { session_id, .. }
            | RdpSessionEvent::Failed { session_id, .. }
            | RdpSessionEvent::Closed { session_id, .. } => *session_id,
        };
        let Some(session) = self.rdp_sessions.get_mut(&session_id) else {
            return;
        };
        if matches!(
            session.status,
            RdpSessionStatus::Failed | RdpSessionStatus::Disconnected
        ) {
            // 失败后队列中可能仍有旧帧；新连接使用独立 ID，终态不允许被旧事件复活。
            return;
        }
        if session.status == RdpSessionStatus::AwaitingCertificate
            && matches!(
                event,
                RdpSessionEvent::Connected { .. } | RdpSessionEvent::Frame { .. }
            )
        {
            // 证书异常可能发生在服务器重定向期间，旧画面不能恢复已暂停的认证状态。
            return;
        }
        let mut released_image = None;
        let notice = match event {
            RdpSessionEvent::CertificateRequired { prompt, .. } => {
                session.status = RdpSessionStatus::AwaitingCertificate;
                session.input = None;
                session.worker_guard = None;
                session.pending_certificate = Some(*prompt);
                session.message = Some("请确认 RDP 服务器证书后重新建立连接".to_string());
                released_image = session.image.take();
                session.frame_size = None;
                Some("请确认 RDP 服务器证书".to_string())
            }
            RdpSessionEvent::Connected { .. } => {
                session.status = RdpSessionStatus::Connected;
                session.message = Some("RDP 已连接".to_string());
                Some("RDP 已连接".to_string())
            }
            RdpSessionEvent::Frame {
                width,
                height,
                bgra,
                ..
            } => {
                // 新帧替换旧帧时立即释放旧纹理；否则远程桌面持续刷新会在图集中累积纹理。
                // 损坏帧不替换现有画面，因此只在应用成功后才把旧纹理加入释放列表。
                let previous_image = session.image.clone();
                if session.apply_frame(width, height, bgra) {
                    released_image = previous_image;
                    session.status = RdpSessionStatus::Connected;
                } else {
                    session.message = Some("收到损坏的 RDP 桌面帧，已丢弃".to_string());
                }
                None
            }
            RdpSessionEvent::Failed { message, .. } => {
                self.finish_rdp_session(session_id, RdpSessionStatus::Failed, message.clone());
                Some(message)
            }
            RdpSessionEvent::Closed { message, .. } => {
                self.finish_rdp_session(
                    session_id,
                    RdpSessionStatus::Disconnected,
                    message.clone(),
                );
                Some(message)
            }
        };
        if let Some(image) = released_image {
            cx.drop_image(image, None);
        }
        if let Some(notice) = notice {
            self.placeholder_notice = notice;
        }
        self.open_next_rdp_certificate_prompt();
    }

    /// 重连保留原标签位置，但使用新会话 ID 隔离旧 worker 的迟到消息。
    pub(crate) fn reconnect_rdp_session(&mut self, session_id: usize, cx: &mut Context<Self>) {
        let Some((link_id, _)) = self.rdp_session_link_and_tab(session_id) else {
            self.placeholder_notice = "RDP 会话不存在".to_string();
            return;
        };
        let Some(link) = self.rdp_link_with_credentials(link_id) else {
            return;
        };
        let Some(rdp) = link.rdp_config().cloned() else {
            return;
        };
        self.restart_rdp_session(session_id, link, rdp, cx);
    }

    /// 成功创建 worker 后才替换会话；启动失败仍保留原标签和可重试的失败原因。
    fn restart_rdp_session(
        &mut self,
        session_id: usize,
        link: ConnectionLinkConfig,
        rdp: RdpLinkConfig,
        cx: &mut Context<Self>,
    ) {
        let Some((_, tab_id)) = self.rdp_session_link_and_tab(session_id) else {
            return;
        };
        let new_session_id = self.next_rdp_session_id;
        self.next_rdp_session_id += 1;
        let (input, events, guard) = match spawn_rdp_worker(new_session_id, rdp) {
            Ok(worker) => worker,
            Err(error) => {
                let message = format!("无法重新建立 RDP 会话：{error:#}");
                self.finish_rdp_session(session_id, RdpSessionStatus::Failed, message.clone());
                self.placeholder_notice = message;
                return;
            }
        };
        self.disconnect_rdp_session(session_id);
        let session = RdpSessionState::connecting(new_session_id, &link, input, guard);
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            tab.kind = TabKind::RdpSession {
                session_id: new_session_id,
            };
            tab.title = session.title.clone();
        }
        self.rdp_sessions.insert(new_session_id, session);
        Self::spawn_rdp_event_pump(cx, events);
        self.placeholder_notice = "正在重新建立 RDP 连接...".to_string();
    }

    /// 终态和重连启动失败共用清理，不能只改状态而留下仍会回传帧的旧 worker。
    fn finish_rdp_session(&mut self, session_id: usize, status: RdpSessionStatus, message: String) {
        if self.rdp_input_session_id == Some(session_id) {
            self.release_rdp_input();
        }
        if let Some(session) = self.rdp_sessions.get_mut(&session_id) {
            session.status = status;
            session.input = None;
            session.worker_guard = None;
            session.pending_certificate = None;
            session.frame_size = None;
            session.message = Some(message);
            if let Some(image) = session.image.take() {
                self.pending_rdp_image_drops.push(image);
            }
        }
        self.close_rdp_certificate_prompt_for_session(session_id);
    }

    /// 显示所属会话的证书；握手已结束，因此不会在弹窗存在期间占用等待中的网络连接。
    pub(crate) fn open_rdp_certificate_prompt(&mut self, session_id: usize) {
        if self.connection_dialog.is_some() {
            self.placeholder_notice = "请先处理当前弹窗".to_string();
            return;
        }
        let Some(prompt) = self
            .rdp_sessions
            .get(&session_id)
            .filter(|session| session.status == RdpSessionStatus::AwaitingCertificate)
            .and_then(|session| session.pending_certificate.clone())
        else {
            return;
        };
        self.connection_dialog = Some(ConnectionDialogState::RdpCertificate(
            ConnectionRdpCertificatePromptState {
                session_id,
                prompt,
                error_message: None,
            },
        ));
    }

    /// 空闲时依次展示待确认会话，不覆盖 SVN、SSH 或编辑操作的弹窗。
    pub(crate) fn open_next_rdp_certificate_prompt(&mut self) {
        if self.connection_dialog.is_some() {
            return;
        }
        let next = self
            .rdp_sessions
            .values()
            .filter(|session| {
                session.status == RdpSessionStatus::AwaitingCertificate
                    && session.pending_certificate.is_some()
            })
            .map(|session| session.id)
            .min();
        if let Some(session_id) = next {
            self.open_rdp_certificate_prompt(session_id);
        }
    }

    /// 拒绝只影响仍匹配本次握手的会话；旧弹窗不能关闭新请求。
    pub(crate) fn reject_rdp_certificate_prompt(
        &mut self,
        displayed: &ConnectionRdpCertificatePromptState,
    ) {
        if let Some(session) = self.rdp_sessions.get_mut(&displayed.session_id)
            && session.pending_certificate.as_ref() == Some(&displayed.prompt)
        {
            session.pending_certificate = None;
            session.status = RdpSessionStatus::Failed;
            session.message = Some("已拒绝 RDP 服务器证书".to_string());
        }
        self.close_rdp_certificate_prompt_if_matches(displayed);
        self.open_next_svn_certificate_prompt();
        self.open_next_rdp_certificate_prompt();
    }

    /// 明确批准后再重新握手；永久信任须成功落盘，临时信任只注入新 worker 的连接快照。
    pub(crate) fn respond_rdp_certificate_prompt(
        &mut self,
        displayed: &ConnectionRdpCertificatePromptState,
        decision: RdpCertificateDecision,
        cx: &mut Context<Self>,
    ) {
        if decision == RdpCertificateDecision::Reject {
            self.reject_rdp_certificate_prompt(displayed);
            return;
        }
        let Some(link_id) = self
            .rdp_sessions
            .get(&displayed.session_id)
            .filter(|session| {
                session.status == RdpSessionStatus::AwaitingCertificate
                    && session.pending_certificate.as_ref() == Some(&displayed.prompt)
            })
            .map(|session| session.link_id)
        else {
            self.close_rdp_certificate_prompt_if_matches(displayed);
            self.placeholder_notice = "RDP 证书确认已失效，请重新连接".to_string();
            self.open_next_rdp_certificate_prompt();
            return;
        };
        let trust = displayed.prompt.trust();
        let mut candidate = self.config.clone();
        if let Err(error) = candidate
            .connections
            .trust_rdp_certificate(link_id, trust.clone())
        {
            self.report_rdp_certificate_error(displayed, format!("RDP 证书确认失败：{error}"));
            return;
        }
        if decision == RdpCertificateDecision::TrustPermanently {
            if let Err(error) = self.config_manager.save(&candidate) {
                self.report_rdp_certificate_error(
                    displayed,
                    format!("RDP 证书信任保存失败，尚未继续连接：{error}"),
                );
                return;
            }
            self.config = candidate;
        }
        let Some(link) = self.rdp_link_with_credentials(link_id) else {
            return;
        };
        let Some(mut rdp) = link.rdp_config().cloned() else {
            return;
        };
        rdp.trusted_certificate = Some(trust);
        self.restart_rdp_session(displayed.session_id, link, rdp, cx);
        self.open_next_svn_certificate_prompt();
        self.open_next_rdp_certificate_prompt();
    }

    /// 保存错误保持在当前确认框内，用户仍可重试、改为本次信任或拒绝。
    fn report_rdp_certificate_error(
        &mut self,
        displayed: &ConnectionRdpCertificatePromptState,
        message: String,
    ) {
        if let Some(ConnectionDialogState::RdpCertificate(current)) =
            self.connection_dialog.as_mut()
            && current.session_id == displayed.session_id
            && current.prompt.request_id == displayed.prompt.request_id
        {
            current.error_message = Some(message.clone());
        }
        if let Some(session) = self.rdp_sessions.get_mut(&displayed.session_id) {
            session.message = Some(message.clone());
        }
        self.placeholder_notice = message;
    }

    /// 仅清理与响应相同的握手弹窗，不误删同会话的新证书。
    fn close_rdp_certificate_prompt_if_matches(
        &mut self,
        displayed: &ConnectionRdpCertificatePromptState,
    ) {
        if matches!(&self.connection_dialog, Some(ConnectionDialogState::RdpCertificate(current))
            if current.session_id == displayed.session_id && current.prompt.request_id == displayed.prompt.request_id)
        {
            self.connection_dialog = None;
        }
    }

    /// 会话移除或重连时清理其证书弹窗。
    fn close_rdp_certificate_prompt_for_session(&mut self, session_id: usize) {
        if matches!(&self.connection_dialog, Some(ConnectionDialogState::RdpCertificate(current)) if current.session_id == session_id)
        {
            self.connection_dialog = None;
        }
    }

    /// 返回 RDP 会话关联的链接和标签 ID。
    fn rdp_session_link_and_tab(&self, session_id: usize) -> Option<(ConnectionNodeId, usize)> {
        let link_id = self.rdp_sessions.get(&session_id)?.link_id;
        let tab_id = self.tabs.iter().find_map(|tab| {
            matches!(tab.kind, TabKind::RdpSession { session_id: id } if id == session_id)
                .then_some(tab.id)
        })?;
        Some((link_id, tab_id))
    }

    /// 断开指定 RDP 会话；输入句柄析构时会通知后台 worker 立即关闭。
    pub(crate) fn disconnect_rdp_session(&mut self, session_id: usize) {
        self.close_rdp_certificate_prompt_for_session(session_id);
        if self.rdp_input_session_id == Some(session_id) {
            self.release_rdp_input();
        }
        if let Some(mut session) = self.rdp_sessions.remove(&session_id)
            && let Some(image) = session.image.take()
        {
            self.pending_rdp_image_drops.push(image);
        }
    }

    /// 断开所有 RDP 会话。
    pub(crate) fn disconnect_all_rdp_sessions(&mut self) {
        let session_ids = self.rdp_sessions.keys().copied().collect::<Vec<_>>();
        for session_id in session_ids {
            self.disconnect_rdp_session(session_id);
        }
    }

    /// 关闭指定链接下全部 RDP 标签和会话。
    pub(crate) fn close_rdp_sessions_for_link(&mut self, link_id: ConnectionNodeId) {
        let tab_ids = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let TabKind::RdpSession { session_id } = tab.kind else {
                    return None;
                };
                (self.rdp_sessions.get(&session_id)?.link_id == link_id).then_some(tab.id)
            })
            .collect::<Vec<_>>();
        for tab_id in tab_ids {
            self.close_tab(tab_id);
        }
        let orphan_session_ids = self
            .rdp_sessions
            .iter()
            .filter_map(|(session_id, session)| (session.link_id == link_id).then_some(*session_id))
            .collect::<Vec<_>>();
        for session_id in orphan_session_ids {
            self.disconnect_rdp_session(session_id);
        }
    }

    /// 只保留指定 RDP 标签的会话；非 RDP 标签会断开全部桌面会话。
    pub(crate) fn retain_rdp_session_for_tab_kind(&mut self, kept_kind: &TabKind) {
        let kept_session_id = match kept_kind {
            TabKind::RdpSession { session_id } => Some(*session_id),
            TabKind::Empty
            | TabKind::LogSource { .. }
            | TabKind::JstackAnalysis { .. }
            | TabKind::RuntimeAnalysis { .. }
            | TabKind::SshTerminal { .. }
            | TabKind::RemoteFileManager { .. }
            | TabKind::Assistant { .. } => None,
        };
        let session_ids = self
            .rdp_sessions
            .keys()
            .copied()
            .filter(|session_id| Some(*session_id) != kept_session_id)
            .collect::<Vec<_>>();
        for session_id in session_ids {
            self.disconnect_rdp_session(session_id);
        }
    }

    /// 释放曾经收到输入的会话；不依赖当前标签，避免直接创建新标签后释放错会话。
    pub(crate) fn release_rdp_input(&mut self) {
        if let Some(session_id) = self.rdp_input_session_id.take() {
            self.send_rdp_command(session_id, RdpInputCommand::ReleaseAll);
        }
    }

    /// 将图像回收与输入生命周期绑定到主窗口，覆盖失焦、切出应用和直接切换标签。
    pub(crate) fn update_rdp_view_lifecycle(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = self.ensure_input_focus_handles(cx).rdp.clone();
        if self.rdp_input_subscriptions.is_empty() {
            let blur = cx.on_blur(&focus, window, |app, _, _| app.release_rdp_input());
            let activation = cx.observe_window_activation(window, |app, window, _| {
                if !window.is_window_active() {
                    app.release_rdp_input();
                }
            });
            self.rdp_input_subscriptions = vec![blur, activation];
        }
        let active_session = match self.active_tab_kind() {
            TabKind::RdpSession { session_id } => Some(session_id),
            _ => None,
        };
        if self.rdp_input_session_id.is_some_and(|session_id| {
            Some(session_id) != active_session
                || !focus.is_focused(window)
                || !window.is_window_active()
        }) {
            self.release_rdp_input();
        }
        for image in self.pending_rdp_image_drops.drain(..) {
            // 渲染期间当前窗口已从 App 的窗口表移出，必须显式传入才能释放其 atlas。
            cx.drop_image(image, Some(window));
        }
    }

    /// macOS 的纯修饰键变化不会生成 KeyDown/KeyUp，必须独立同步。
    pub(crate) fn handle_rdp_modifiers_changed(
        &mut self,
        session_id: usize,
        modifiers: Modifiers,
        caps_lock: bool,
    ) {
        self.send_rdp_command(
            session_id,
            RdpInputCommand::ModifiersChanged {
                modifiers: rdp_key_modifiers(modifiers),
                caps_lock,
            },
        );
    }

    /// 处理 RDP 桌面按键按下。
    pub(crate) fn handle_rdp_key_down(&mut self, session_id: usize, keystroke: &Keystroke) {
        self.send_rdp_command(
            session_id,
            RdpInputCommand::KeyDown {
                key: keystroke.key.clone(),
                key_char: keystroke.key_char.clone(),
                modifiers: rdp_key_modifiers(keystroke.modifiers),
            },
        );
    }

    /// 处理 RDP 桌面按键释放。
    pub(crate) fn handle_rdp_key_up(&mut self, session_id: usize, keystroke: &Keystroke) {
        self.send_rdp_command(
            session_id,
            RdpInputCommand::KeyUp {
                key: keystroke.key.clone(),
                modifiers: rdp_key_modifiers(keystroke.modifiers),
            },
        );
    }

    /// 处理 RDP 桌面鼠标移动；窗口坐标会换算为远端桌面像素坐标。
    pub(crate) fn handle_rdp_mouse_move(
        &mut self,
        session_id: usize,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) {
        let Some((x, y)) = self.rdp_remote_position(session_id, position) else {
            return;
        };
        if let Some(session) = self.rdp_sessions.get_mut(&session_id) {
            session.last_pointer_position = Some((x, y));
        }
        self.send_rdp_command(
            session_id,
            RdpInputCommand::MouseMove {
                x,
                y,
                modifiers: rdp_key_modifiers(modifiers),
            },
        );
    }

    /// 处理 RDP 桌面鼠标按钮按下或释放。
    pub(crate) fn handle_rdp_mouse_button(
        &mut self,
        session_id: usize,
        button: MouseButton,
        is_pressed: bool,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) {
        let Some(button) = rdp_mouse_button(button) else {
            return;
        };
        // 鼠标移出视口后在外部释放时，沿用最后一次桌面内坐标，避免远端按钮一直处于按下状态。
        let mapped_position = self.rdp_remote_position(session_id, position).or_else(|| {
            (!is_pressed)
                .then(|| self.rdp_sessions.get(&session_id)?.last_pointer_position)
                .flatten()
        });
        let Some((x, y)) = mapped_position else {
            return;
        };
        if let Some(session) = self.rdp_sessions.get_mut(&session_id) {
            session.last_pointer_position = Some((x, y));
        }
        self.send_rdp_command(
            session_id,
            RdpInputCommand::MouseButton {
                button,
                is_pressed,
                x,
                y,
                modifiers: rdp_key_modifiers(modifiers),
            },
        );
    }

    /// 处理 RDP 桌面滚轮事件。
    pub(crate) fn handle_rdp_scroll(&mut self, session_id: usize, event: &ScrollWheelEvent) {
        let Some((x, y)) = self.rdp_remote_position(session_id, event.position) else {
            return;
        };
        let delta = event.delta.pixel_delta(px(100.0));
        let modifiers = rdp_key_modifiers(event.modifiers);
        let vertical_units = rdp_wheel_rotation_units(delta.y);
        if vertical_units != 0 {
            self.send_rdp_command(
                session_id,
                RdpInputCommand::Wheel {
                    x,
                    y,
                    is_vertical: true,
                    rotation_units: vertical_units,
                    modifiers,
                },
            );
        }
        let horizontal_units = rdp_wheel_rotation_units(delta.x);
        if horizontal_units != 0 {
            self.send_rdp_command(
                session_id,
                RdpInputCommand::Wheel {
                    x,
                    y,
                    is_vertical: false,
                    rotation_units: horizontal_units,
                    modifiers,
                },
            );
        }
    }

    /// 把窗口鼠标位置换算为远端桌面坐标；图像按 Contain 缩放后居中显示。
    fn rdp_remote_position(
        &self,
        session_id: usize,
        position: Point<Pixels>,
    ) -> Option<(u16, u16)> {
        let session = self.rdp_sessions.get(&session_id)?;
        rdp_remote_position_in_bounds(
            position,
            session.viewport_scroll.bounds(),
            session.frame_size?,
        )
    }

    /// 向指定 RDP 会话发送输入命令。
    fn send_rdp_command(&mut self, session_id: usize, command: RdpInputCommand) -> bool {
        if !matches!(
            command,
            RdpInputCommand::ReleaseAll | RdpInputCommand::Close
        ) {
            if self
                .rdp_input_session_id
                .is_some_and(|previous| previous != session_id)
            {
                self.release_rdp_input();
            }
            self.rdp_input_session_id = Some(session_id);
        }
        self.rdp_sessions
            .get(&session_id)
            .and_then(|session| session.input.as_ref())
            .is_some_and(|input| input.send(command))
    }
}

/// 在给定视口内按 Contain 规则把窗口坐标换算为远端桌面像素坐标。
fn rdp_remote_position_in_bounds(
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
    frame_size: (u16, u16),
) -> Option<(u16, u16)> {
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let (frame_width, frame_height) = frame_size;
    let frame_width = f32::from(frame_width);
    let frame_height = f32::from(frame_height);
    if frame_width <= 0.0 || frame_height <= 0.0 {
        return None;
    }
    let scale = (width / frame_width).min(height / frame_height);
    if scale <= 0.0 {
        return None;
    }
    let offset_x = (width - frame_width * scale) / 2.0;
    let offset_y = (height - frame_height * scale) / 2.0;
    let local_x = f32::from(position.x - bounds.left()) - offset_x;
    let local_y = f32::from(position.y - bounds.top()) - offset_y;
    if local_x < 0.0
        || local_y < 0.0
        || local_x > frame_width * scale
        || local_y > frame_height * scale
    {
        return None;
    }
    let x = (local_x / scale).floor().clamp(0.0, frame_width - 1.0) as u16;
    let y = (local_y / scale).floor().clamp(0.0, frame_height - 1.0) as u16;
    Some((x, y))
}

/// 把 GPUI 修饰键转换为 RDP 修饰键快照。
fn rdp_key_modifiers(modifiers: Modifiers) -> RdpKeyModifiers {
    RdpKeyModifiers {
        control: modifiers.control,
        alt: modifiers.alt,
        shift: modifiers.shift,
        platform: modifiers.platform,
    }
}

/// 把 GPUI 鼠标按钮转换为 RDP 鼠标按钮；导航键不支持。
fn rdp_mouse_button(button: MouseButton) -> Option<RdpMouseButton> {
    match button {
        MouseButton::Left => Some(RdpMouseButton::Left),
        MouseButton::Right => Some(RdpMouseButton::Right),
        MouseButton::Middle => Some(RdpMouseButton::Middle),
        MouseButton::Navigate(_) => None,
    }
}

/// 把像素滚动量换算为 RDP 滚轮单位；100 像素约等于一个滚轮刻度（120 单位）。
fn rdp_wheel_rotation_units(delta: Pixels) -> i16 {
    (f32::from(delta) * 1.2).round().clamp(-32767.0, 32767.0) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{bounds, point, px, size};

    /// 验证桌面按 Contain 居中显示时鼠标坐标映射正确，黑边区域不误触远端。
    #[test]
    fn rdp_pointer_mapping_accounts_for_letterbox() {
        let viewport = bounds(point(px(10.0), px(20.0)), size(px(1000.0), px(1000.0)));
        // 1000×500 桌面在 1000×1000 视口内按 1:1 渲染，上下各留 250 像素黑边。
        assert_eq!(
            rdp_remote_position_in_bounds(point(px(510.0), px(520.0)), viewport, (1000, 500)),
            Some((500, 250))
        );
        assert!(
            rdp_remote_position_in_bounds(point(px(510.0), px(100.0)), viewport, (1000, 500))
                .is_none()
        );
        assert!(
            rdp_remote_position_in_bounds(point(px(2000.0), px(520.0)), viewport, (1000, 500))
                .is_none()
        );
    }

    /// 验证滚轮像素量按 100 像素一个刻度换算。
    #[test]
    fn rdp_wheel_units_scale_pixel_delta() {
        assert_eq!(rdp_wheel_rotation_units(px(100.0)), 120);
        assert_eq!(rdp_wheel_rotation_units(px(-50.0)), -60);
    }
}
