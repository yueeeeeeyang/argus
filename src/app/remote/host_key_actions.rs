//! SSH 主机指纹确认：先可靠保存再允许鉴权，防止过期弹窗和并发确认覆盖信任记录。

use crate::app::{
    ArgusApp, ConnectionDialogState, ConnectionHostKeyPromptState, HostKeyPromptOwner,
};
use crate::remote::remote_file::{RemoteFileCommand, RemoteFileStatus};
use crate::remote::terminal::{PendingHostKey, TerminalCommand, TerminalStatus};

impl ArgusApp {
    /// 会话分别保留待确认指纹，依次展示，避免终端与 SFTP 同时连接时覆盖弹窗。
    pub(crate) fn open_next_host_key_prompt(&mut self) {
        if self.connection_dialog.is_some() {
            return;
        }
        let terminal = self
            .terminal_sessions
            .values()
            .filter(|session| session.status == TerminalStatus::AwaitingHostKey)
            .filter_map(|session| {
                session
                    .pending_host_key
                    .clone()
                    .map(|pending| (session.id, session.link_id, pending))
            })
            .min_by_key(|(id, _, _)| *id);
        if let Some((session_id, link_id, pending)) = terminal {
            self.open_host_key_prompt(session_id, link_id, pending);
            return;
        }
        let file = self
            .remote_file_sessions
            .values()
            .filter(|session| session.status == RemoteFileStatus::AwaitingHostKey)
            .filter_map(|session| {
                session
                    .pending_host_key
                    .clone()
                    .map(|pending| (session.id, session.link_id, pending))
            })
            .min_by_key(|(id, _, _)| *id);
        if let Some((session_id, link_id, pending)) = file {
            self.open_remote_file_host_key_prompt(session_id, link_id, pending);
        }
    }

    /// 校验弹窗对应的会话与握手快照；关闭、重连或被替换的请求不能授权当前连接。
    fn is_current_host_key_prompt(&self, prompt: &ConnectionHostKeyPromptState) -> bool {
        if !matches!(&self.connection_dialog, Some(ConnectionDialogState::ConfirmHostKey(current)) if current == prompt)
        {
            return false;
        }
        let pending = match prompt.owner {
            HostKeyPromptOwner::Terminal { session_id } => self
                .terminal_sessions
                .get(&session_id)
                .filter(|session| {
                    session.link_id == prompt.link_id
                        && session.status == TerminalStatus::AwaitingHostKey
                })
                .and_then(|session| session.pending_host_key.as_ref()),
            HostKeyPromptOwner::RemoteFile { session_id } => self
                .remote_file_sessions
                .get(&session_id)
                .filter(|session| {
                    session.link_id == prompt.link_id
                        && session.status == RemoteFileStatus::AwaitingHostKey
                })
                .and_then(|session| session.pending_host_key.as_ref()),
        };
        pending
            == Some(&PendingHostKey {
                host: prompt.host.clone(),
                port: prompt.port,
                fingerprint: prompt.fingerprint.clone(),
                previous_fingerprint: prompt.previous_fingerprint.clone(),
            })
            && self.config.connections.link(prompt.link_id).is_some()
    }

    /// 持久化用户明确确认的指纹后通知对应 worker；任一步失败都保留弹窗并说明原因。
    pub(crate) fn confirm_connection_host_key_prompt(
        &mut self,
        prompt: ConnectionHostKeyPromptState,
    ) {
        if !self.is_current_host_key_prompt(&prompt) {
            self.placeholder_notice = "主机指纹确认请求已失效，请重新连接".to_string();
            return;
        }
        let current = self
            .config
            .connections
            .trusted_fingerprint(&prompt.host, prompt.port);
        if current != prompt.previous_fingerprint.as_deref()
            && current != Some(prompt.fingerprint.as_str())
        {
            self.report_host_key_prompt_error(
                "其他会话已更新该主机的指纹，请拒绝并重新连接后核对".to_string(),
            );
            return;
        }
        let mut candidate = self.config.clone();
        candidate
            .connections
            .trust_host_key(&prompt.host, prompt.port, &prompt.fingerprint);
        if let Err(error) = self.config_manager.save(&candidate) {
            self.report_host_key_prompt_error(format!("主机指纹保存失败，尚未继续连接：{error}"));
            return;
        }
        let sent = match prompt.owner {
            HostKeyPromptOwner::Terminal { session_id } => self
                .terminal_sessions
                .get(&session_id)
                .and_then(|session| session.command_sender.as_ref())
                .is_some_and(|sender| sender.send(TerminalCommand::TrustHostKey).is_ok()),
            HostKeyPromptOwner::RemoteFile { session_id } => self
                .remote_file_sessions
                .get(&session_id)
                .and_then(|session| session.command_sender.as_ref())
                .is_some_and(|sender| sender.send(RemoteFileCommand::TrustHostKey).is_ok()),
        };
        if !sent {
            let mut message = "主机指纹确认未生效，连接已结束，请重新连接".to_string();
            if let Err(error) = self.config_manager.save(&self.config) {
                message.push_str(&format!(
                    "；原指纹回滚保存失败，磁盘可能保留新指纹：{error}"
                ));
            }
            self.report_host_key_prompt_error(message);
            return;
        }
        self.config = candidate;
        let message = "已保存 SSH 主机指纹，继续连接...".to_string();
        match prompt.owner {
            HostKeyPromptOwner::Terminal { session_id } => {
                if let Some(session) = self.terminal_sessions.get_mut(&session_id) {
                    session.pending_host_key = None;
                    session.status = TerminalStatus::Connecting;
                    session.message = Some(message.clone());
                }
            }
            HostKeyPromptOwner::RemoteFile { session_id } => {
                if let Some(session) = self.remote_file_sessions.get_mut(&session_id) {
                    session.pending_host_key = None;
                    session.status = RemoteFileStatus::Connecting;
                    session.message = Some(message.clone());
                }
            }
        }
        self.connection_dialog = None;
        self.placeholder_notice = message;
        self.open_next_svn_certificate_prompt();
    }

    /// 保存失败必须在当前确认框中可见，允许用户重试或拒绝，不能显示为成功。
    fn report_host_key_prompt_error(&mut self, message: String) {
        if let Some(ConnectionDialogState::ConfirmHostKey(prompt)) = &mut self.connection_dialog {
            prompt.error_message = Some(message.clone());
        }
        self.placeholder_notice = message;
    }
}

#[cfg(test)]
#[path = "host_key_tests.rs"]
mod tests;
