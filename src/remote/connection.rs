//! 文件职责：维护链接工作区的持久化配置、目录树索引和表单校验规则。
//! 创建日期：2026-06-26
//! 修改日期：2026-10-29
//! 作者：Argus 开发团队
//! 主要功能：提供 SSH、SMB、Git、SVN、RDP 链接目录、表单校验、过滤索引和受信主机配置。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::rdp_certificate::RdpCertificateTrust;
use super::svn_tls::SvnCertificateTrust;

/// 链接目录和链接共享的节点 ID 类型，便于 UI 在同一棵树中统一选中、展开和定位。
pub(crate) type ConnectionNodeId = usize;

/// 可跨连接复用的账号密码凭据 ID。
pub(crate) type ConnectionCredentialId = usize;

/// SSH 连接默认端口；新增链接表单未填写端口时使用该值。
pub(crate) const DEFAULT_SSH_PORT: u16 = 22;
/// SMB 连接默认端口；新增 SMB 链接表单未填写端口时使用该值。
pub(crate) const DEFAULT_SMB_PORT: u16 = 445;
/// RDP 默认端口。
pub(crate) const DEFAULT_RDP_PORT: u16 = 3389;
/// RDP 默认桌面宽度。
pub(crate) const DEFAULT_RDP_DESKTOP_WIDTH: u16 = 1600;
/// RDP 默认桌面高度。
pub(crate) const DEFAULT_RDP_DESKTOP_HEIGHT: u16 = 900;

/// 链接工作区持久化配置，保存目录、远程链接、共享凭据和已确认的主机指纹。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ConnectionConfig {
    /// 下一个可分配的目录或链接 ID。
    #[serde(default = "default_next_connection_id")]
    pub next_id: ConnectionNodeId,
    /// 用户创建的链接目录，根目录不单独落盘，使用 `parent_id = None` 表示根层级。
    #[serde(default)]
    pub directories: Vec<ConnectionDirectoryConfig>,
    /// 用户创建的远程链接；旧配置中的 SSH 链接会通过 `ssh` 字段兼容读取。
    #[serde(default)]
    pub links: Vec<ConnectionLinkConfig>,
    /// 可跨连接复用的账号密码凭据元数据；密码本身只保存在系统凭据库。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<ConnectionCredentialConfig>,
    /// 下一个可分配的凭据 ID。
    #[serde(
        default = "default_next_credential_id",
        skip_serializing_if = "is_default_next_credential_id"
    )]
    pub next_credential_id: ConnectionCredentialId,
    /// 已经由用户确认可信的主机指纹。
    #[serde(default)]
    pub trusted_hosts: Vec<TrustedHostKeyConfig>,
    /// 用户确认的 SVN HTTPS 证书例外，仅作用于指定链接和服务端点。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_svn_certificates: Vec<TrustedSvnCertificateConfig>,
    /// 系统凭据库不可用时保存的连接机密密文；键为凭据账户名，值为本地密文。
    ///
    /// 凭据库可用时该表始终为空——设置文件中不会出现任何机密，无论明文还是密文。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, String>,
}

impl Default for ConnectionConfig {
    /// 构造空链接配置，保证旧配置升级后链接工作区可直接打开。
    fn default() -> Self {
        Self {
            next_id: default_next_connection_id(),
            directories: Vec::new(),
            links: Vec::new(),
            credentials: Vec::new(),
            next_credential_id: default_next_credential_id(),
            trusted_hosts: Vec::new(),
            trusted_svn_certificates: Vec::new(),
            secrets: BTreeMap::new(),
        }
    }
}

impl ConnectionConfig {
    /// 返回经过边界修正后的配置副本，避免坏配置造成 ID 冲突或端口越界。
    pub(crate) fn normalized(mut self) -> Self {
        let mut used_ids = BTreeSet::new();
        self.directories.retain(|directory| {
            directory.id > 0 && used_ids.insert(directory.id) && !directory.name.trim().is_empty()
        });
        // 这里只做结构性收敛（ID、名称、协议），不重复做协议字段校验。
        //
        // 原因：密码等机密保存在系统凭据库中，读取可能因凭据库被锁或设置文件来自其他机器而
        // 失败。若在此按“字段不完整”丢弃链接，用户会在毫无提示的情况下失去整条连接配置——
        // 那是不可接受的数据丢失。字段问题由新增/编辑对话框与连接动作显式报错。
        self.links.retain(|link| {
            link.id > 0
                && used_ids.insert(link.id)
                && !link.name.trim().is_empty()
                && link.protocol().is_some()
        });
        let mut used_credential_ids = BTreeSet::new();
        self.credentials.retain(|credential| {
            credential.id > 0
                && used_credential_ids.insert(credential.id)
                && !credential.name.trim().is_empty()
                && !credential.username.trim().is_empty()
                && !credential.allowed_protocols.is_empty()
        });
        for credential in &mut self.credentials {
            credential.name = normalized_required_text(&credential.name);
            credential.username = normalized_required_text(&credential.username);
            credential.domain = normalized_optional_text(credential.domain.take());
            credential.allowed_protocols.retain(|protocol| {
                matches!(
                    protocol,
                    ConnectionLinkKind::Ssh
                        | ConnectionLinkKind::Smb
                        | ConnectionLinkKind::Svn
                        | ConnectionLinkKind::Rdp
                )
            });
            credential
                .allowed_protocols
                .sort_by_key(|protocol| match protocol {
                    ConnectionLinkKind::Ssh => 0,
                    ConnectionLinkKind::Smb => 1,
                    ConnectionLinkKind::Svn => 2,
                    ConnectionLinkKind::Git => 3,
                    ConnectionLinkKind::Rdp => 4,
                });
            credential.allowed_protocols.dedup();
        }
        self.credentials
            .retain(|credential| !credential.allowed_protocols.is_empty());
        // 同一用户名只保留一个默认凭据，避免新建连接时出现不确定的默认选择。
        let mut default_usernames = BTreeSet::new();
        for credential in &mut self.credentials {
            if credential.is_default
                && !default_usernames.insert(credential.username.to_ascii_lowercase())
            {
                credential.is_default = false;
            }
        }
        self.next_credential_id = self
            .next_credential_id
            .max(
                used_credential_ids
                    .iter()
                    .next_back()
                    .copied()
                    .unwrap_or_default()
                    + 1,
            )
            .max(default_next_credential_id());

        let directory_ids = self
            .directories
            .iter()
            .map(|directory| directory.id)
            .collect::<BTreeSet<_>>();
        self.directories.retain(|directory| {
            directory
                .parent_id
                .is_none_or(|parent_id| directory_ids.contains(&parent_id))
        });
        self.links.retain(|link| {
            link.parent_id
                .is_none_or(|parent_id| directory_ids.contains(&parent_id))
        });
        for link in &mut self.links {
            link.name = normalized_required_text(&link.name);
            if let Some(ssh) = link.ssh.as_mut() {
                ssh.host = normalized_required_text(&ssh.host);
                ssh.username = normalized_required_text(&ssh.username);
                ssh.private_key_path = normalized_optional_text(ssh.private_key_path.take());
                ssh.private_key_passphrase =
                    normalized_optional_secret_text(ssh.private_key_passphrase.take());
                if ssh.port == 0 {
                    ssh.port = DEFAULT_SSH_PORT;
                }
            }
            if let Some(smb) = link.smb.as_mut() {
                smb.host = normalized_required_text(&smb.host);
                smb.share = normalized_smb_share_name(&smb.share);
                smb.initial_dir = normalized_smb_initial_dir(&smb.initial_dir);
                smb.domain = normalized_optional_text(smb.domain.take());
                smb.username = normalized_required_text(&smb.username);
                if smb.port == 0 {
                    smb.port = DEFAULT_SMB_PORT;
                }
            }
            if let Some(git) = link.git.take() {
                link.git = git.normalized_for_save().ok();
            }
            if let Some(svn) = link.svn.take() {
                link.svn = svn.normalized_for_save().ok();
            }
            if let Some(rdp) = link.rdp.as_mut() {
                rdp.retain_matching_certificate();
            }
        }
        for directory in &mut self.directories {
            directory.name = normalized_required_text(&directory.name);
        }
        self.trusted_hosts.retain(|host| {
            host.port > 0 && !host.host.trim().is_empty() && !host.fingerprint.trim().is_empty()
        });
        for host in &mut self.trusted_hosts {
            host.host = normalized_required_text(&host.host);
            host.fingerprint = normalized_required_text(&host.fingerprint);
        }
        self.retain_valid_svn_certificates();
        self.next_id = self
            .next_id
            .max(used_ids.iter().next_back().copied().unwrap_or_default() + 1)
            .max(default_next_connection_id());
        self
    }

    /// 返回指定 ID 的共用凭据。
    pub(crate) fn credential(
        &self,
        credential_id: ConnectionCredentialId,
    ) -> Option<&ConnectionCredentialConfig> {
        self.credentials
            .iter()
            .find(|credential| credential.id == credential_id)
    }

    /// 返回指定 ID 的共用凭据可变引用。
    pub(crate) fn credential_mut(
        &mut self,
        credential_id: ConnectionCredentialId,
    ) -> Option<&mut ConnectionCredentialConfig> {
        self.credentials
            .iter_mut()
            .find(|credential| credential.id == credential_id)
    }

    /// 统计仍引用指定凭据的连接数量。
    pub(crate) fn credential_usage_count(&self, credential_id: ConnectionCredentialId) -> usize {
        self.links
            .iter()
            .filter(|link| link.credential_id() == Some(credential_id))
            .count()
    }

    /// 返回可用于指定协议的凭据，按名称排序并保持稳定顺序。
    pub(crate) fn credentials_for_protocol(
        &self,
        protocol: ConnectionLinkKind,
    ) -> Vec<&ConnectionCredentialConfig> {
        let mut credentials = self
            .credentials
            .iter()
            .filter(|credential| credential.supports_protocol(protocol))
            .collect::<Vec<_>>();
        credentials.sort_by(|left, right| {
            right
                .is_default
                .cmp(&left.is_default)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });
        credentials
    }

    /// 返回指定协议下唯一的默认凭据，用于新建连接时预选。
    pub(crate) fn default_credential_for_new_link(
        &self,
        protocol: ConnectionLinkKind,
    ) -> Option<&ConnectionCredentialConfig> {
        let mut matches = self
            .credentials
            .iter()
            .filter(|credential| credential.is_default && credential.supports_protocol(protocol));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// 校验连接绑定的凭据存在且允许当前协议。
    pub(crate) fn validate_link_credential(
        &self,
        credential_id: Option<ConnectionCredentialId>,
        protocol: ConnectionLinkKind,
    ) -> Result<(), ConnectionValidationError> {
        let Some(credential_id) = credential_id else {
            return Ok(());
        };
        let credential = self
            .credential(credential_id)
            .ok_or(ConnectionValidationError::CredentialNotFound)?;
        if !credential.supports_protocol(protocol) {
            return Err(ConnectionValidationError::CredentialProtocolMismatch);
        }
        Ok(())
    }

    /// 生成不冲突的凭据名称，供手动密码自动保存为共用凭据时使用。
    pub(crate) fn unique_credential_name(&self, base: &str) -> String {
        let base = normalized_required_text(base);
        let base = if base.is_empty() {
            "共用凭据".to_string()
        } else {
            base
        };
        if !self
            .credentials
            .iter()
            .any(|credential| credential.name.eq_ignore_ascii_case(&base))
        {
            return base;
        }
        for suffix in 2.. {
            let candidate = format!("{base} ({suffix})");
            if !self
                .credentials
                .iter()
                .any(|credential| credential.name.eq_ignore_ascii_case(&candidate))
            {
                return candidate;
            }
        }
        unreachable!("凭据名称后缀必须能找到可用值")
    }

    /// 新建共用凭据并返回凭据 ID。
    pub(crate) fn create_credential(
        &mut self,
        name: &str,
        username: &str,
        domain: Option<String>,
        allowed_protocols: Vec<ConnectionLinkKind>,
        is_default: bool,
        password: &str,
    ) -> Result<ConnectionCredentialId, ConnectionValidationError> {
        let name = validate_required_text(name, ConnectionValidationError::MissingName)?;
        let username =
            validate_required_text(username, ConnectionValidationError::MissingUsername)?;
        if password.is_empty() {
            return Err(ConnectionValidationError::MissingCredentialPassword);
        }
        let allowed_protocols = normalized_credential_protocols(allowed_protocols)?;
        if self
            .credentials
            .iter()
            .any(|credential| credential.name.eq_ignore_ascii_case(&name))
        {
            return Err(ConnectionValidationError::DuplicateCredentialName);
        }

        let id = self.next_credential_id;
        self.next_credential_id = self.next_credential_id.saturating_add(1);
        if is_default {
            self.clear_default_credential(&username, id);
        }
        self.credentials.push(ConnectionCredentialConfig {
            id,
            name,
            username,
            domain: normalized_optional_text(domain),
            allowed_protocols,
            is_default,
            password: password.to_string(),
        });
        Ok(id)
    }

    /// 更新共用凭据；`password = None` 表示保留原密码。
    pub(crate) fn update_credential(
        &mut self,
        credential_id: ConnectionCredentialId,
        name: &str,
        username: &str,
        domain: Option<String>,
        allowed_protocols: Vec<ConnectionLinkKind>,
        is_default: bool,
        password: Option<&str>,
    ) -> Result<(), ConnectionValidationError> {
        let name = validate_required_text(name, ConnectionValidationError::MissingName)?;
        let username =
            validate_required_text(username, ConnectionValidationError::MissingUsername)?;
        if let Some(password) = password
            && password.is_empty()
        {
            return Err(ConnectionValidationError::MissingCredentialPassword);
        }
        let allowed_protocols = normalized_credential_protocols(allowed_protocols)?;
        if self.credentials.iter().any(|credential| {
            credential.id != credential_id && credential.name.eq_ignore_ascii_case(&name)
        }) {
            return Err(ConnectionValidationError::DuplicateCredentialName);
        }
        // 被连接使用的协议不能被移出允许范围，否则这些连接会失去密码来源。
        for link in &self.links {
            if link.credential_id() == Some(credential_id)
                && let Some(protocol) = link.protocol()
                && !allowed_protocols.contains(&protocol)
            {
                return Err(ConnectionValidationError::CredentialProtocolMismatch);
            }
        }
        if !self
            .credentials
            .iter()
            .any(|credential| credential.id == credential_id)
        {
            return Err(ConnectionValidationError::CredentialNotFound);
        }
        if is_default {
            self.clear_default_credential(&username, credential_id);
        }
        let credential = self
            .credential_mut(credential_id)
            .ok_or(ConnectionValidationError::CredentialNotFound)?;
        credential.name = name;
        credential.username = username;
        credential.domain = normalized_optional_text(domain);
        credential.allowed_protocols = allowed_protocols;
        credential.is_default = is_default;
        if let Some(password) = password {
            credential.password = password.to_string();
        }
        Ok(())
    }

    /// 删除未被任何连接引用的共用凭据。
    pub(crate) fn delete_credential(
        &mut self,
        credential_id: ConnectionCredentialId,
    ) -> Result<(), ConnectionValidationError> {
        let usage = self.credential_usage_count(credential_id);
        if usage > 0 {
            return Err(ConnectionValidationError::CredentialInUse(usage));
        }
        let previous_len = self.credentials.len();
        self.credentials
            .retain(|credential| credential.id != credential_id);
        if self.credentials.len() == previous_len {
            return Err(ConnectionValidationError::CredentialNotFound);
        }
        Ok(())
    }

    /// 清除同用户名其他凭据的默认标记。
    fn clear_default_credential(&mut self, username: &str, keep_id: ConnectionCredentialId) {
        for credential in &mut self.credentials {
            if credential.id != keep_id && credential.username.eq_ignore_ascii_case(username) {
                credential.is_default = false;
            }
        }
    }

    /// 根据当前选中节点推导新增目录的父目录；仅选中目录时创建子目录。
    pub(crate) fn parent_for_new_directory(
        &self,
        selected_id: Option<ConnectionNodeId>,
    ) -> Option<ConnectionNodeId> {
        selected_id.filter(|selected_id| self.is_directory(*selected_id))
    }

    /// 根据当前选中节点推导新增链接的父目录；选中链接时使用其父目录。
    pub(crate) fn parent_for_new_link(
        &self,
        selected_id: Option<ConnectionNodeId>,
    ) -> Option<ConnectionNodeId> {
        self.parent_for_new_node(selected_id)
    }

    /// 创建目录并返回新目录 ID。
    pub(crate) fn add_directory(
        &mut self,
        parent_id: Option<ConnectionNodeId>,
        name: &str,
    ) -> Result<ConnectionNodeId, ConnectionValidationError> {
        let name = validate_node_name(name)?;
        self.validate_parent_directory(parent_id)?;
        self.validate_sibling_name_available(parent_id, &name, None)?;

        let id = self.take_next_id();
        self.directories.push(ConnectionDirectoryConfig {
            id,
            parent_id,
            name,
            expanded: true,
        });
        if let Some(parent_id) = parent_id
            && let Some(parent) = self.directory_mut(parent_id)
        {
            parent.expanded = true;
        }
        Ok(id)
    }

    /// 创建 SSH 链接并返回新链接 ID。
    pub(crate) fn add_ssh_link(
        &mut self,
        parent_id: Option<ConnectionNodeId>,
        name: &str,
        ssh: SshLinkConfig,
    ) -> Result<ConnectionNodeId, ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let ssh = ssh.normalized_for_save()?;
        self.validate_link_credential(ssh.credential_id, ConnectionLinkKind::Ssh)?;
        self.validate_parent_directory(parent_id)?;
        self.validate_sibling_name_available(parent_id, &name, None)?;

        let id = self.take_next_id();
        self.links.push(ConnectionLinkConfig {
            id,
            parent_id,
            name,
            ssh: Some(ssh),
            smb: None,
            git: None,
            svn: None,
            rdp: None,
        });
        if let Some(parent_id) = parent_id
            && let Some(parent) = self.directory_mut(parent_id)
        {
            parent.expanded = true;
        }
        Ok(id)
    }

    /// 创建 SMB 链接并返回新链接 ID。
    pub(crate) fn add_smb_link(
        &mut self,
        parent_id: Option<ConnectionNodeId>,
        name: &str,
        smb: SmbLinkConfig,
    ) -> Result<ConnectionNodeId, ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let smb = smb.normalized_for_save()?;
        self.validate_link_credential(smb.credential_id, ConnectionLinkKind::Smb)?;
        self.validate_parent_directory(parent_id)?;
        self.validate_sibling_name_available(parent_id, &name, None)?;

        let id = self.take_next_id();
        self.links.push(ConnectionLinkConfig {
            id,
            parent_id,
            name,
            ssh: None,
            smb: Some(smb),
            git: None,
            svn: None,
            rdp: None,
        });
        if let Some(parent_id) = parent_id
            && let Some(parent) = self.directory_mut(parent_id)
        {
            parent.expanded = true;
        }
        Ok(id)
    }

    /// 创建 Git 仓库链接并返回新链接 ID。
    pub(crate) fn add_git_link(
        &mut self,
        parent_id: Option<ConnectionNodeId>,
        name: &str,
        git: GitLinkConfig,
    ) -> Result<ConnectionNodeId, ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let git = git.normalized_for_save()?;
        self.validate_parent_directory(parent_id)?;
        self.validate_sibling_name_available(parent_id, &name, None)?;

        let id = self.take_next_id();
        self.links.push(ConnectionLinkConfig {
            id,
            parent_id,
            name,
            ssh: None,
            smb: None,
            git: Some(git),
            svn: None,
            rdp: None,
        });
        if let Some(parent_id) = parent_id
            && let Some(parent) = self.directory_mut(parent_id)
        {
            parent.expanded = true;
        }
        Ok(id)
    }

    /// 创建 SVN 仓库链接并返回新链接 ID。
    pub(crate) fn add_svn_link(
        &mut self,
        parent_id: Option<ConnectionNodeId>,
        name: &str,
        svn: SvnLinkConfig,
    ) -> Result<ConnectionNodeId, ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let svn = svn.normalized_for_save()?;
        self.validate_link_credential(svn.credential_id, ConnectionLinkKind::Svn)?;
        self.validate_parent_directory(parent_id)?;
        self.validate_sibling_name_available(parent_id, &name, None)?;

        let id = self.take_next_id();
        self.links.push(ConnectionLinkConfig {
            id,
            parent_id,
            name,
            ssh: None,
            smb: None,
            git: None,
            svn: Some(svn),
            rdp: None,
        });
        if let Some(parent_id) = parent_id
            && let Some(parent) = self.directory_mut(parent_id)
        {
            parent.expanded = true;
        }
        Ok(id)
    }

    /// 创建 RDP 远程桌面链接并返回新链接 ID。
    pub(crate) fn add_rdp_link(
        &mut self,
        parent_id: Option<ConnectionNodeId>,
        name: &str,
        rdp: RdpLinkConfig,
    ) -> Result<ConnectionNodeId, ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let rdp = rdp.normalized_for_save()?;
        self.validate_link_credential(rdp.credential_id, ConnectionLinkKind::Rdp)?;
        self.validate_parent_directory(parent_id)?;
        self.validate_sibling_name_available(parent_id, &name, None)?;

        let id = self.take_next_id();
        self.links.push(ConnectionLinkConfig {
            id,
            parent_id,
            name,
            ssh: None,
            smb: None,
            git: None,
            svn: None,
            rdp: Some(rdp),
        });
        if let Some(parent_id) = parent_id
            && let Some(parent) = self.directory_mut(parent_id)
        {
            parent.expanded = true;
        }
        Ok(id)
    }

    /// 重命名目录；同级重名校验会忽略当前目录自身。
    pub(crate) fn update_directory(
        &mut self,
        directory_id: ConnectionNodeId,
        name: &str,
    ) -> Result<(), ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let parent_id = self
            .directory(directory_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?
            .parent_id;
        self.validate_sibling_name_available(parent_id, &name, Some(directory_id))?;
        let directory = self
            .directory_mut(directory_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        directory.name = name;
        Ok(())
    }

    /// 更新 SSH 链接名称和连接参数；同级重名校验会忽略当前链接自身。
    pub(crate) fn update_ssh_link(
        &mut self,
        link_id: ConnectionNodeId,
        name: &str,
        ssh: SshLinkConfig,
    ) -> Result<(), ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let ssh = ssh.normalized_for_save()?;
        self.validate_link_credential(ssh.credential_id, ConnectionLinkKind::Ssh)?;
        let parent_id = self
            .link(link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?
            .parent_id;
        self.validate_sibling_name_available(parent_id, &name, Some(link_id))?;
        let link = self
            .links
            .iter_mut()
            .find(|link| link.id == link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        link.name = name;
        link.ssh = Some(ssh);
        link.smb = None;
        link.git = None;
        link.svn = None;
        link.rdp = None;
        self.trusted_svn_certificates
            .retain(|trusted| trusted.link_id != link_id);
        Ok(())
    }

    /// 更新 SMB 链接名称和连接参数；同级重名校验会忽略当前链接自身。
    pub(crate) fn update_smb_link(
        &mut self,
        link_id: ConnectionNodeId,
        name: &str,
        smb: SmbLinkConfig,
    ) -> Result<(), ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let smb = smb.normalized_for_save()?;
        self.validate_link_credential(smb.credential_id, ConnectionLinkKind::Smb)?;
        let parent_id = self
            .link(link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?
            .parent_id;
        self.validate_sibling_name_available(parent_id, &name, Some(link_id))?;
        let link = self
            .links
            .iter_mut()
            .find(|link| link.id == link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        link.name = name;
        link.ssh = None;
        link.smb = Some(smb);
        link.git = None;
        link.svn = None;
        link.rdp = None;
        self.trusted_svn_certificates
            .retain(|trusted| trusted.link_id != link_id);
        Ok(())
    }

    /// 更新 Git 链接名称和仓库参数；同级重名校验会忽略当前链接自身。
    pub(crate) fn update_git_link(
        &mut self,
        link_id: ConnectionNodeId,
        name: &str,
        git: GitLinkConfig,
    ) -> Result<(), ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let git = git.normalized_for_save()?;
        let parent_id = self
            .link(link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?
            .parent_id;
        self.validate_sibling_name_available(parent_id, &name, Some(link_id))?;
        let link = self
            .links
            .iter_mut()
            .find(|link| link.id == link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        link.name = name;
        link.ssh = None;
        link.smb = None;
        link.git = Some(git);
        link.svn = None;
        link.rdp = None;
        self.trusted_svn_certificates
            .retain(|trusted| trusted.link_id != link_id);
        Ok(())
    }

    /// 更新 SVN 链接名称和仓库参数；同级重名校验会忽略当前链接自身。
    pub(crate) fn update_svn_link(
        &mut self,
        link_id: ConnectionNodeId,
        name: &str,
        svn: SvnLinkConfig,
    ) -> Result<(), ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let svn = svn.normalized_for_save()?;
        self.validate_link_credential(svn.credential_id, ConnectionLinkKind::Svn)?;
        let parent_id = self
            .link(link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?
            .parent_id;
        self.validate_sibling_name_available(parent_id, &name, Some(link_id))?;
        let link = self
            .links
            .iter_mut()
            .find(|link| link.id == link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        link.name = name;
        link.ssh = None;
        link.smb = None;
        link.git = None;
        link.svn = Some(svn);
        link.rdp = None;
        self.retain_valid_svn_certificates();
        Ok(())
    }

    /// 更新 RDP 链接名称和连接参数；同级重名校验会忽略当前链接自身。
    pub(crate) fn update_rdp_link(
        &mut self,
        link_id: ConnectionNodeId,
        name: &str,
        rdp: RdpLinkConfig,
    ) -> Result<(), ConnectionValidationError> {
        let name = validate_node_name(name)?;
        let mut rdp = rdp.normalized_for_save()?;
        self.validate_link_credential(rdp.credential_id, ConnectionLinkKind::Rdp)?;
        let parent_id = self
            .link(link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?
            .parent_id;
        self.validate_sibling_name_available(parent_id, &name, Some(link_id))?;
        let link = self
            .links
            .iter_mut()
            .find(|link| link.id == link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        // 表单不携带证书例外；只在端点不变时继承当前链接已经确认的指纹。
        if rdp.trusted_certificate.is_none() {
            rdp.trusted_certificate = link.rdp.as_ref().and_then(|previous| {
                previous
                    .trusted_certificate
                    .as_ref()
                    .filter(|trust| trust.matches_endpoint(&rdp.host, rdp.port))
                    .cloned()
            });
        }
        link.name = name;
        link.ssh = None;
        link.smb = None;
        link.git = None;
        link.svn = None;
        link.rdp = Some(rdp);
        self.retain_valid_svn_certificates();
        Ok(())
    }

    /// 仅在链接仍指向相同主机和端口时保存确认结果，避免旧弹窗扩大信任范围。
    pub(crate) fn trust_rdp_certificate(
        &mut self,
        link_id: ConnectionNodeId,
        certificate: RdpCertificateTrust,
    ) -> Result<(), ConnectionValidationError> {
        if !certificate.is_valid() {
            return Err(ConnectionValidationError::InvalidRdpCertificateTrust);
        }
        let link = self
            .links
            .iter_mut()
            .find(|link| link.id == link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        if link.protocol() != Some(ConnectionLinkKind::Rdp) {
            return Err(ConnectionValidationError::RdpCertificateEndpointMismatch);
        }
        let rdp = link
            .rdp
            .as_mut()
            .ok_or(ConnectionValidationError::RdpCertificateEndpointMismatch)?;
        if !certificate.matches_endpoint(&rdp.host, rdp.port) {
            return Err(ConnectionValidationError::RdpCertificateEndpointMismatch);
        }
        rdp.trusted_certificate = Some(certificate);
        Ok(())
    }

    /// 把已有链接移动到指定目录；`parent_id = None` 表示移动到链接树根层级。
    ///
    /// 参数：`link_id` 是待移动链接，`parent_id` 是新的父目录。
    /// 返回值：父目录实际改变时返回 `true`；原本已位于目标目录时返回 `false`。
    /// 错误：链接或父目录不存在、目标目录存在同名节点时拒绝移动且不修改配置。
    pub(crate) fn move_link(
        &mut self,
        link_id: ConnectionNodeId,
        parent_id: Option<ConnectionNodeId>,
    ) -> Result<bool, ConnectionValidationError> {
        let link = self
            .link(link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        let current_parent_id = link.parent_id;
        let link_name = link.name.clone();
        self.validate_parent_directory(parent_id)?;
        if current_parent_id == parent_id {
            return Ok(false);
        }
        self.validate_sibling_name_available(parent_id, &link_name, Some(link_id))?;

        let link = self
            .links
            .iter_mut()
            .find(|link| link.id == link_id)
            .ok_or(ConnectionValidationError::NodeNotFound)?;
        link.parent_id = parent_id;
        if let Some(parent_id) = parent_id
            && let Some(parent) = self.directory_mut(parent_id)
        {
            // 拖入已收起目录后立即展开，使用户能够看见移动结果。
            parent.expanded = true;
        }
        Ok(true)
    }

    /// 删除目录或链接；目录必须为空，避免误删整棵子树。
    pub(crate) fn delete_node(
        &mut self,
        node_id: ConnectionNodeId,
    ) -> Result<ConnectionDeletedNodeKind, ConnectionValidationError> {
        if self.directory(node_id).is_some() {
            if !self.is_directory_empty(node_id) {
                return Err(ConnectionValidationError::DirectoryNotEmpty);
            }
            self.directories.retain(|directory| directory.id != node_id);
            return Ok(ConnectionDeletedNodeKind::Directory);
        }

        if self.link(node_id).is_some() {
            // 依据链接协议推导删除结果类型；协议缺失属于损坏配置，
            // 显式归类为 UnknownLink 而非默认按 SSH 处理，避免误导用户。
            let deleted_kind = self
                .link(node_id)
                .and_then(ConnectionLinkConfig::protocol)
                .map(ConnectionDeletedNodeKind::from)
                .unwrap_or(ConnectionDeletedNodeKind::UnknownLink);
            self.links.retain(|link| link.id != node_id);
            self.trusted_svn_certificates
                .retain(|trusted| trusted.link_id != node_id);
            return Ok(deleted_kind);
        }

        Err(ConnectionValidationError::NodeNotFound)
    }

    /// 切换目录展开状态；非目录节点返回 `false`。
    pub(crate) fn toggle_directory_expanded(&mut self, directory_id: ConnectionNodeId) -> bool {
        let Some(directory) = self.directory_mut(directory_id) else {
            return false;
        };
        directory.expanded = !directory.expanded;
        true
    }

    /// 收起所有目录并返回实际发生变化的目录数量。
    pub(crate) fn collapse_all(&mut self) -> usize {
        let mut collapsed_count = 0;
        for directory in &mut self.directories {
            if directory.expanded {
                directory.expanded = false;
                collapsed_count += 1;
            }
        }
        collapsed_count
    }

    /// 生成链接目录树的可见行；过滤模式会保留命中节点及其祖先。
    pub(crate) fn visible_rows(
        &self,
        query: &str,
        selected_id: Option<ConnectionNodeId>,
    ) -> Vec<ConnectionTreeRow> {
        let query = query.trim().to_ascii_lowercase();
        let is_filtering = !query.is_empty();
        let visible_ids = if is_filtering {
            self.filtered_node_ids(&query)
        } else {
            BTreeSet::new()
        };
        let child_index = self.child_index();
        let mut rows = Vec::new();
        self.collect_visible_rows(
            None,
            0,
            &child_index,
            &visible_ids,
            is_filtering,
            selected_id,
            &[],
            &mut rows,
        );
        rows
    }

    /// 返回指定链接配置。
    pub(crate) fn link(&self, link_id: ConnectionNodeId) -> Option<&ConnectionLinkConfig> {
        self.links.iter().find(|link| link.id == link_id)
    }

    /// 把共用凭据密码回填到引用它的连接内存字段。
    ///
    /// 参数说明：
    /// - `only_credential_id`：只回填指定凭据；`None` 表示全部共用凭据。
    pub(crate) fn rehydrate_credential_passwords(
        &mut self,
        only_credential_id: Option<ConnectionCredentialId>,
    ) {
        let passwords = self
            .credentials
            .iter()
            .filter(|credential| {
                only_credential_id.is_none_or(|credential_id| credential.id == credential_id)
            })
            .map(|credential| (credential.id, credential.password.clone()))
            .collect::<BTreeMap<_, _>>();
        for link in &mut self.links {
            let Some(credential_id) = link.credential_id() else {
                continue;
            };
            if let Some(password) = passwords.get(&credential_id)
                && !password.is_empty()
            {
                link.apply_credential_password(password);
            }
        }
    }

    /// 返回指定目录配置。
    pub(crate) fn directory(
        &self,
        directory_id: ConnectionNodeId,
    ) -> Option<&ConnectionDirectoryConfig> {
        self.directories
            .iter()
            .find(|directory| directory.id == directory_id)
    }

    /// 返回新增/编辑链接时可选的目录列表，第一项为根目录。
    ///
    /// 名称按树层级缩进，便于同名目录区分；目录 ID 顺序与来源树一致。
    pub(crate) fn directory_choices(&self) -> Vec<(Option<ConnectionNodeId>, String)> {
        let mut choices = vec![(None, "根目录".to_string())];
        let mut visited = BTreeSet::new();
        self.collect_directory_choices(None, 0, &mut visited, &mut choices);
        choices
    }

    /// 递归收集目录选项，避免损坏配置中的父指针形成死循环。
    fn collect_directory_choices(
        &self,
        parent_id: Option<ConnectionNodeId>,
        depth: usize,
        visited: &mut BTreeSet<ConnectionNodeId>,
        choices: &mut Vec<(Option<ConnectionNodeId>, String)>,
    ) {
        for directory in self
            .directories
            .iter()
            .filter(|directory| directory.parent_id == parent_id)
        {
            if !visited.insert(directory.id) {
                continue;
            }
            choices.push((
                Some(directory.id),
                format!("{}{}", "  ".repeat(depth), directory.name),
            ));
            self.collect_directory_choices(Some(directory.id), depth + 1, visited, choices);
        }
    }

    /// 返回目录的完整展示路径；根目录返回固定文案。
    pub(crate) fn directory_display_path(&self, directory_id: Option<ConnectionNodeId>) -> String {
        let Some(directory_id) = directory_id else {
            return "根目录".to_string();
        };
        let mut names = Vec::new();
        let mut current = Some(directory_id);
        let mut visited = BTreeSet::new();
        while let Some(id) = current {
            if !visited.insert(id) {
                break;
            }
            let Some(directory) = self.directory(id) else {
                break;
            };
            names.push(directory.name.clone());
            current = directory.parent_id;
        }
        if names.is_empty() {
            "根目录".to_string()
        } else {
            names.reverse();
            names.join(" / ")
        }
    }

    /// 判断节点是否为目录。
    pub(crate) fn is_directory(&self, node_id: ConnectionNodeId) -> bool {
        self.directory(node_id).is_some()
    }

    /// 判断节点是否为 SSH 链接。
    pub(crate) fn is_link(&self, node_id: ConnectionNodeId) -> bool {
        self.link(node_id).is_some()
    }

    /// 返回目录或链接的父目录 ID。
    pub(crate) fn parent_id_for_node(&self, node_id: ConnectionNodeId) -> Option<ConnectionNodeId> {
        self.node_parent_id(node_id)
    }

    /// 判断目录是否没有任何直接子目录和链接。
    pub(crate) fn is_directory_empty(&self, directory_id: ConnectionNodeId) -> bool {
        !self
            .directories
            .iter()
            .any(|directory| directory.parent_id == Some(directory_id))
            && !self
                .links
                .iter()
                .any(|link| link.parent_id == Some(directory_id))
    }

    /// 保存或更新用户确认过的主机指纹。
    pub(crate) fn trust_host_key(&mut self, host: &str, port: u16, fingerprint: &str) {
        let host = normalized_required_text(host);
        let fingerprint = normalized_required_text(fingerprint);
        if let Some(existing) = self
            .trusted_hosts
            .iter_mut()
            .find(|trusted| trusted.host == host && trusted.port == port)
        {
            existing.fingerprint = fingerprint;
            return;
        }

        self.trusted_hosts.push(TrustedHostKeyConfig {
            host,
            port,
            fingerprint,
        });
    }

    /// 查询指定主机端口已经保存的可信指纹。
    pub(crate) fn trusted_fingerprint(&self, host: &str, port: u16) -> Option<&str> {
        let normalized_host = host.trim();
        self.trusted_hosts
            .iter()
            .find(|trusted| trusted.host == normalized_host && trusted.port == port)
            .map(|trusted| trusted.fingerprint.as_str())
    }

    /// 查询指定链接和 HTTPS 地址已确认的证书；链接、主机、端口任一不匹配均返回空。
    pub(crate) fn trusted_svn_certificate(
        &self,
        link_id: ConnectionNodeId,
        url: &str,
    ) -> Option<&SvnCertificateTrust> {
        let link_url = self.svn_certificate_url(link_id)?;
        let requested_url = url::Url::parse(url).ok()?;
        let mut records = self
            .trusted_svn_certificates
            .iter()
            .filter(|trusted| trusted.link_id == link_id);
        let certificate = &records.next()?.certificate;
        // 重复记录无法证明哪条来自最近一次确认，必须重新由用户确认。
        if records.next().is_some()
            || !certificate.is_valid()
            || !certificate.matches_url(&link_url)
            || !certificate.matches_url(&requested_url)
        {
            return None;
        }
        Some(certificate)
    }

    /// 保存用户明确确认的证书，替换该链接已有记录；证书或链接端点无效时返回错误且不修改配置。
    pub(crate) fn trust_svn_certificate(
        &mut self,
        link_id: ConnectionNodeId,
        mut certificate: SvnCertificateTrust,
    ) -> Result<(), ConnectionValidationError> {
        if self.link(link_id).is_none() {
            return Err(ConnectionValidationError::NodeNotFound);
        }
        if !certificate.is_valid() {
            return Err(ConnectionValidationError::InvalidSvnCertificateTrust);
        }
        let link_url = self
            .svn_certificate_url(link_id)
            .ok_or(ConnectionValidationError::SvnCertificateEndpointMismatch)?;
        if !certificate.matches_url(&link_url) {
            return Err(ConnectionValidationError::SvnCertificateEndpointMismatch);
        }
        certificate.allowed_failures.sort_unstable();
        certificate.allowed_failures.dedup();
        self.trusted_svn_certificates
            .retain(|trusted| trusted.link_id != link_id);
        self.trusted_svn_certificates
            .push(TrustedSvnCertificateConfig {
                link_id,
                certificate,
            });
        Ok(())
    }

    /// 返回唯一 SVN 协议链接的仓库地址，拒绝混合协议的损坏配置。
    fn svn_certificate_url(&self, link_id: ConnectionNodeId) -> Option<url::Url> {
        let link = self.link(link_id)?;
        if link.protocol() != Some(ConnectionLinkKind::Svn) {
            return None;
        }
        url::Url::parse(&link.svn.as_ref()?.url).ok()
    }

    /// 清除失去归属、端点变更、无效或重复的信任记录，避免旧确认被应用到新链接。
    fn retain_valid_svn_certificates(&mut self) {
        let mut record_counts = BTreeMap::new();
        for trusted in &self.trusted_svn_certificates {
            *record_counts.entry(trusted.link_id).or_insert(0_usize) += 1;
        }
        let link_urls = record_counts
            .keys()
            .filter_map(|&link_id| self.svn_certificate_url(link_id).map(|url| (link_id, url)))
            .collect::<BTreeMap<_, _>>();
        self.trusted_svn_certificates.retain(|trusted| {
            record_counts.get(&trusted.link_id) == Some(&1)
                && trusted.certificate.is_valid()
                && link_urls
                    .get(&trusted.link_id)
                    .is_some_and(|url| trusted.certificate.matches_url(url))
        });
    }

    /// 根据选中节点推导新节点父目录的内部实现。
    fn parent_for_new_node(
        &self,
        selected_id: Option<ConnectionNodeId>,
    ) -> Option<ConnectionNodeId> {
        let selected_id = selected_id?;
        if self.is_directory(selected_id) {
            Some(selected_id)
        } else {
            self.link(selected_id).and_then(|link| link.parent_id)
        }
    }

    /// 分配一个新的节点 ID，并推进下一个 ID 游标。
    fn take_next_id(&mut self) -> ConnectionNodeId {
        let id = self.next_id.max(default_next_connection_id());
        self.next_id = id + 1;
        id
    }

    /// 返回可变目录配置。
    fn directory_mut(
        &mut self,
        directory_id: ConnectionNodeId,
    ) -> Option<&mut ConnectionDirectoryConfig> {
        self.directories
            .iter_mut()
            .find(|directory| directory.id == directory_id)
    }

    /// 校验父节点必须为空或已存在目录。
    fn validate_parent_directory(
        &self,
        parent_id: Option<ConnectionNodeId>,
    ) -> Result<(), ConnectionValidationError> {
        if parent_id.is_some_and(|id| self.directory(id).is_none()) {
            return Err(ConnectionValidationError::ParentNotFound);
        }
        Ok(())
    }

    /// 校验同一目录下的目录和链接名称不能重复。
    fn validate_sibling_name_available(
        &self,
        parent_id: Option<ConnectionNodeId>,
        name: &str,
        ignored_id: Option<ConnectionNodeId>,
    ) -> Result<(), ConnectionValidationError> {
        let normalized_name = name.trim();
        let directory_conflict = self.directories.iter().any(|directory| {
            directory.parent_id == parent_id
                && Some(directory.id) != ignored_id
                && directory.name == normalized_name
        });
        let link_conflict = self.links.iter().any(|link| {
            link.parent_id == parent_id
                && Some(link.id) != ignored_id
                && link.name == normalized_name
        });
        if directory_conflict || link_conflict {
            Err(ConnectionValidationError::DuplicateName)
        } else {
            Ok(())
        }
    }

    /// 构建父目录到直接子节点的索引，保留用户创建顺序。
    fn child_index(&self) -> BTreeMap<Option<ConnectionNodeId>, Vec<ConnectionChildRef>> {
        let mut index: BTreeMap<Option<ConnectionNodeId>, Vec<ConnectionChildRef>> =
            BTreeMap::new();
        for directory in &self.directories {
            index
                .entry(directory.parent_id)
                .or_default()
                .push(ConnectionChildRef::Directory(directory.id));
        }
        for link in &self.links {
            index
                .entry(link.parent_id)
                .or_default()
                .push(ConnectionChildRef::Link(link.id));
        }
        index
    }

    /// 收集过滤命中的节点及其祖先节点。
    fn filtered_node_ids(&self, query: &str) -> BTreeSet<ConnectionNodeId> {
        let mut ids = BTreeSet::new();
        for directory in &self.directories {
            if directory.name.to_ascii_lowercase().contains(query) {
                self.insert_node_with_ancestors(directory.id, &mut ids);
            }
        }
        for link in &self.links {
            if link.matches_query(query) {
                self.insert_node_with_ancestors(link.id, &mut ids);
            }
        }
        ids
    }

    /// 将节点自身和所有祖先目录加入可见集合。
    fn insert_node_with_ancestors(
        &self,
        node_id: ConnectionNodeId,
        ids: &mut BTreeSet<ConnectionNodeId>,
    ) {
        ids.insert(node_id);
        let mut parent_id = self.node_parent_id(node_id);
        while let Some(current_parent_id) = parent_id {
            if !ids.insert(current_parent_id) {
                break;
            }
            parent_id = self
                .directory(current_parent_id)
                .and_then(|directory| directory.parent_id);
        }
    }

    /// 返回目录或链接的父目录 ID。
    fn node_parent_id(&self, node_id: ConnectionNodeId) -> Option<ConnectionNodeId> {
        self.directory(node_id)
            .and_then(|directory| directory.parent_id)
            .or_else(|| self.link(node_id).and_then(|link| link.parent_id))
    }

    /// 深度优先收集当前父目录下的可见行。
    #[allow(clippy::too_many_arguments)]
    fn collect_visible_rows(
        &self,
        parent_id: Option<ConnectionNodeId>,
        depth: usize,
        child_index: &BTreeMap<Option<ConnectionNodeId>, Vec<ConnectionChildRef>>,
        visible_ids: &BTreeSet<ConnectionNodeId>,
        is_filtering: bool,
        selected_id: Option<ConnectionNodeId>,
        ancestor_continuation_levels: &[usize],
        rows: &mut Vec<ConnectionTreeRow>,
    ) {
        let children = child_index.get(&parent_id).cloned().unwrap_or_default();
        let visible_children = children
            .into_iter()
            .filter(|child| !is_filtering || visible_ids.contains(&child.id()))
            .collect::<Vec<_>>();
        let visible_len = visible_children.len();

        for (index, child) in visible_children.into_iter().enumerate() {
            let has_next_sibling = index + 1 < visible_len;
            match child {
                ConnectionChildRef::Directory(directory_id) => {
                    let Some(directory) = self.directory(directory_id) else {
                        continue;
                    };
                    let has_children = child_index
                        .get(&Some(directory_id))
                        .is_some_and(|children| !children.is_empty());
                    rows.push(ConnectionTreeRow {
                        id: directory.id,
                        parent_id: directory.parent_id,
                        depth,
                        label: directory.name.clone(),
                        tooltip: None,
                        kind: ConnectionTreeRowKind::Directory,
                        expanded: directory.expanded || is_filtering,
                        has_children,
                        is_selected: selected_id == Some(directory.id),
                        has_next_sibling,
                        ancestor_continuation_levels: ancestor_continuation_levels.to_vec(),
                    });
                    if has_children && (directory.expanded || is_filtering) {
                        let mut child_continuation_levels = ancestor_continuation_levels.to_vec();
                        // 与日志目录树同一口径：只有非根目录才把自身竖线位置（depth - 1）传给
                        // 子级作为延续线；根目录向下传递会与一级分支线同位重叠，导致分类下
                        // 最后一个节点竖线穿透分支、无法闭合。
                        if depth > 0 && has_next_sibling {
                            child_continuation_levels.push(depth - 1);
                        }
                        self.collect_visible_rows(
                            Some(directory_id),
                            depth + 1,
                            child_index,
                            visible_ids,
                            is_filtering,
                            selected_id,
                            &child_continuation_levels,
                            rows,
                        );
                    }
                }
                ConnectionChildRef::Link(link_id) => {
                    let Some(link) = self.link(link_id) else {
                        continue;
                    };
                    rows.push(ConnectionTreeRow {
                        id: link.id,
                        parent_id: link.parent_id,
                        depth,
                        label: link.name.clone(),
                        tooltip: Some(link.address_label()),
                        kind: match link.protocol() {
                            Some(ConnectionLinkKind::Smb) => ConnectionTreeRowKind::SmbLink,
                            Some(ConnectionLinkKind::Git) => ConnectionTreeRowKind::GitLink,
                            Some(ConnectionLinkKind::Svn) => ConnectionTreeRowKind::SvnLink,
                            Some(ConnectionLinkKind::Rdp) => ConnectionTreeRowKind::RdpLink,
                            Some(ConnectionLinkKind::Ssh) | None => ConnectionTreeRowKind::SshLink,
                        },
                        expanded: false,
                        has_children: false,
                        is_selected: selected_id == Some(link.id),
                        has_next_sibling,
                        ancestor_continuation_levels: ancestor_continuation_levels.to_vec(),
                    });
                }
            }
        }
    }
}

/// 单个链接目录配置。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ConnectionDirectoryConfig {
    /// 目录节点 ID。
    pub id: ConnectionNodeId,
    /// 父目录 ID；为空表示根层级。
    pub parent_id: Option<ConnectionNodeId>,
    /// 目录展示名称。
    pub name: String,
    /// 是否展开；过滤时 UI 会临时展开命中路径。
    #[serde(default = "default_expanded")]
    pub expanded: bool,
}

/// 单个远程链接配置；同一链接只允许保存一种协议配置。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ConnectionLinkConfig {
    /// 链接节点 ID。
    pub id: ConnectionNodeId,
    /// 父目录 ID；为空表示根层级。
    pub parent_id: Option<ConnectionNodeId>,
    /// 链接展示名称。
    pub name: String,
    /// SSH 连接参数；旧配置文件已经使用该字段，因此保持字段名兼容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshLinkConfig>,
    /// SMB 连接参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smb: Option<SmbLinkConfig>,
    /// Git 仓库连接参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitLinkConfig>,
    /// SVN 仓库连接参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub svn: Option<SvnLinkConfig>,
    /// RDP 远程桌面连接参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rdp: Option<RdpLinkConfig>,
}

/// 可跨连接复用的账号密码凭据。
///
/// 密码只存在于系统凭据库与内存中的 `password` 字段；设置文件只保存名称、用户名、
/// 适用协议和默认标记等元数据。
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ConnectionCredentialConfig {
    /// 凭据稳定 ID。
    pub id: ConnectionCredentialId,
    /// 面向用户展示的凭据名称。
    pub name: String,
    /// 凭据默认用户名；选择凭据时会填入连接表单，连接仍可单独修改用户名。
    pub username: String,
    /// SMB 域或工作组、RDP Windows 域；其他协议忽略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// 允许使用该凭据的协议；至少包含一项。
    pub allowed_protocols: Vec<ConnectionLinkKind>,
    /// 是否作为同用户名新连接的默认凭据。
    #[serde(default)]
    pub is_default: bool,
    /// 运行时密码；不序列化，只从系统凭据库回填。
    #[serde(skip)]
    pub password: String,
}

impl fmt::Debug for ConnectionCredentialConfig {
    /// 输出脱敏调试信息；密码永不进入日志或断言失败文本。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectionCredentialConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("username", &self.username)
            .field("domain", &self.domain)
            .field("allowed_protocols", &self.allowed_protocols)
            .field("is_default", &self.is_default)
            .field(
                "password",
                &(!self.password.is_empty()).then_some("<redacted>"),
            )
            .finish()
    }
}

impl Default for ConnectionCredentialConfig {
    /// 构造空凭据；ID 由 `ConnectionConfig` 分配。
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            username: String::new(),
            domain: None,
            allowed_protocols: Vec::new(),
            is_default: false,
            password: String::new(),
        }
    }
}

impl ConnectionCredentialConfig {
    /// 判断凭据是否允许用于指定协议。
    pub(crate) fn supports_protocol(&self, protocol: ConnectionLinkKind) -> bool {
        self.allowed_protocols.contains(&protocol)
    }

    /// 返回协议的中文短标签，用于凭据列表展示。
    pub(crate) fn protocol_labels(&self) -> String {
        self.allowed_protocols
            .iter()
            .map(|protocol| match protocol {
                ConnectionLinkKind::Ssh => "SSH",
                ConnectionLinkKind::Smb => "SMB",
                ConnectionLinkKind::Git => "Git",
                ConnectionLinkKind::Svn => "SVN",
                ConnectionLinkKind::Rdp => "RDP",
            })
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// 连接机密槽位；决定凭据库账户名与设置文件中本地密文表的键。
///
/// 槽位标识是持久化契约的一部分：一旦发布就不能改名，否则已保存的凭据会失联。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionSecretSlot {
    /// SSH 登录密码。
    SshPassword,
    /// SSH 私钥口令。
    SshKeyPassphrase,
    /// SMB 登录密码。
    SmbPassword,
    /// Git HTTPS 访问令牌。
    GitToken,
    /// Git SSH 私钥口令。
    GitKeyPassphrase,
    /// SVN 登录密码。
    SvnPassword,
    /// SVN SSH 私钥口令。
    SvnKeyPassphrase,
    /// RDP 登录密码。
    RdpPassword,
}

impl ConnectionSecretSlot {
    /// 返回槽位在账户名与密文表中的稳定标识。
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SshPassword => "ssh_password",
            Self::SshKeyPassphrase => "ssh_key_passphrase",
            Self::SmbPassword => "smb_password",
            Self::GitToken => "git_token",
            Self::GitKeyPassphrase => "git_key_passphrase",
            Self::SvnPassword => "svn_password",
            Self::SvnKeyPassphrase => "svn_key_passphrase",
            Self::RdpPassword => "rdp_password",
        }
    }
}

impl ConnectionLinkConfig {
    /// 返回当前协议绑定的共用凭据 ID。
    pub(crate) fn credential_id(&self) -> Option<ConnectionCredentialId> {
        self.ssh
            .as_ref()
            .and_then(|config| config.credential_id)
            .or_else(|| self.smb.as_ref().and_then(|config| config.credential_id))
            .or_else(|| self.svn.as_ref().and_then(|config| config.credential_id))
            .or_else(|| self.rdp.as_ref().and_then(|config| config.credential_id))
    }

    /// 把当前协议绑定到共用凭据，并清空内联密码。
    pub(crate) fn bind_credential(&mut self, credential_id: ConnectionCredentialId) {
        if let Some(ssh) = self.ssh.as_mut() {
            ssh.credential_id = Some(credential_id);
            ssh.password.clear();
        } else if let Some(smb) = self.smb.as_mut() {
            smb.credential_id = Some(credential_id);
            smb.password.clear();
        } else if let Some(svn) = self.svn.as_mut() {
            svn.credential_id = Some(credential_id);
            svn.password = None;
        } else if let Some(rdp) = self.rdp.as_mut() {
            rdp.credential_id = Some(credential_id);
            rdp.password.clear();
        }
    }

    /// 把共用凭据密码写入当前协议的内存字段，供现有连接代码直接使用。
    ///
    /// 说明：该值不会再次序列化；保存时 `secret_slots` 会跳过共用凭据密码。
    pub(crate) fn apply_credential_password(&mut self, password: &str) {
        if let Some(ssh) = self.ssh.as_mut()
            && ssh.credential_id.is_some()
        {
            ssh.password = password.to_string();
        }
        if let Some(smb) = self.smb.as_mut()
            && smb.credential_id.is_some()
        {
            smb.password = password.to_string();
        }
        if let Some(svn) = self.svn.as_mut()
            && svn.credential_id.is_some()
        {
            svn.password = Some(password.to_string());
        }
        if let Some(rdp) = self.rdp.as_mut()
            && rdp.credential_id.is_some()
        {
            rdp.password = password.to_string();
        }
    }

    /// 返回该链接当前携带的全部机密槽位取值；未设置或协议不适用时值为 `None`。
    ///
    /// 说明：返回值是内存中的明文副本，只允许交给 `secret_store` 或远端连接代码，
    /// 不得写入日志、Debug 输出或错误提示。
    pub(crate) fn secret_slots(&self) -> Vec<(ConnectionSecretSlot, Option<String>)> {
        let mut slots = Vec::new();
        if let Some(ssh) = &self.ssh {
            // 共用凭据的密码由 credential/<id>/password 单独保存，连接内不再复制一份。
            if ssh.credential_id.is_none() {
                slots.push((
                    ConnectionSecretSlot::SshPassword,
                    (!ssh.password.is_empty()).then(|| ssh.password.clone()),
                ));
            }
            slots.push((
                ConnectionSecretSlot::SshKeyPassphrase,
                ssh.private_key_passphrase.clone(),
            ));
        }
        if let Some(smb) = &self.smb
            && smb.credential_id.is_none()
        {
            slots.push((
                ConnectionSecretSlot::SmbPassword,
                (!smb.password.is_empty()).then(|| smb.password.clone()),
            ));
        }
        if let Some(git) = &self.git {
            slots.push((ConnectionSecretSlot::GitToken, git.access_token.clone()));
            slots.push((
                ConnectionSecretSlot::GitKeyPassphrase,
                git.private_key_passphrase.clone(),
            ));
        }
        if let Some(svn) = &self.svn {
            if svn.credential_id.is_none() {
                slots.push((ConnectionSecretSlot::SvnPassword, svn.password.clone()));
            }
            slots.push((
                ConnectionSecretSlot::SvnKeyPassphrase,
                svn.private_key_passphrase.clone(),
            ));
        }
        if let Some(rdp) = &self.rdp
            && rdp.credential_id.is_none()
        {
            slots.push((
                ConnectionSecretSlot::RdpPassword,
                (!rdp.password.is_empty()).then(|| rdp.password.clone()),
            ));
        }
        slots
    }

    /// 把一条机密写回内存中的对应槽位；`None` 表示清除该槽位。
    ///
    /// 返回值：槽位属于当前链接协议时返回 `true`，否则返回 `false` 且不修改任何字段。
    pub(crate) fn set_secret_slot(
        &mut self,
        slot: ConnectionSecretSlot,
        value: Option<String>,
    ) -> bool {
        match slot {
            ConnectionSecretSlot::SshPassword => match &mut self.ssh {
                Some(ssh) => {
                    ssh.password = value.unwrap_or_default();
                    true
                }
                None => false,
            },
            ConnectionSecretSlot::SshKeyPassphrase => match &mut self.ssh {
                Some(ssh) => {
                    ssh.private_key_passphrase = value;
                    true
                }
                None => false,
            },
            ConnectionSecretSlot::SmbPassword => match &mut self.smb {
                Some(smb) => {
                    smb.password = value.unwrap_or_default();
                    true
                }
                None => false,
            },
            ConnectionSecretSlot::GitToken => match &mut self.git {
                Some(git) => {
                    git.access_token = value;
                    true
                }
                None => false,
            },
            ConnectionSecretSlot::GitKeyPassphrase => match &mut self.git {
                Some(git) => {
                    git.private_key_passphrase = value;
                    true
                }
                None => false,
            },
            ConnectionSecretSlot::SvnPassword => match &mut self.svn {
                Some(svn) => {
                    svn.password = value;
                    true
                }
                None => false,
            },
            ConnectionSecretSlot::SvnKeyPassphrase => match &mut self.svn {
                Some(svn) => {
                    svn.private_key_passphrase = value;
                    true
                }
                None => false,
            },
            ConnectionSecretSlot::RdpPassword => match &mut self.rdp {
                Some(rdp) => {
                    rdp.password = value.unwrap_or_default();
                    true
                }
                None => false,
            },
        }
    }
}

impl ConnectionLinkConfig {
    /// 返回当前链接协议；缺少协议或同时存在多种协议的损坏配置返回空。
    pub(crate) fn protocol(&self) -> Option<ConnectionLinkKind> {
        let protocols = [
            self.ssh.is_some().then_some(ConnectionLinkKind::Ssh),
            self.smb.is_some().then_some(ConnectionLinkKind::Smb),
            self.git.is_some().then_some(ConnectionLinkKind::Git),
            self.svn.is_some().then_some(ConnectionLinkKind::Svn),
            self.rdp.is_some().then_some(ConnectionLinkKind::Rdp),
        ];
        let mut present = protocols.into_iter().flatten();
        let protocol = present.next()?;
        if present.next().is_some() {
            None
        } else {
            Some(protocol)
        }
    }

    /// 返回 SSH 配置引用。
    pub(crate) fn ssh_config(&self) -> Option<&SshLinkConfig> {
        self.ssh.as_ref()
    }

    /// 返回 SMB 配置引用。
    pub(crate) fn smb_config(&self) -> Option<&SmbLinkConfig> {
        self.smb.as_ref()
    }

    /// 返回 Git 配置引用。
    pub(crate) fn git_config(&self) -> Option<&GitLinkConfig> {
        self.git.as_ref()
    }

    /// 返回 SVN 配置引用。
    pub(crate) fn svn_config(&self) -> Option<&SvnLinkConfig> {
        self.svn.as_ref()
    }

    /// 返回 RDP 配置引用。
    pub(crate) fn rdp_config(&self) -> Option<&RdpLinkConfig> {
        self.rdp.as_ref()
    }

    /// 返回状态栏、标签和悬浮提示可展示的远程地址。
    pub(crate) fn address_label(&self) -> String {
        match self.protocol() {
            Some(ConnectionLinkKind::Ssh) => self
                .ssh
                .as_ref()
                .map(|ssh| format!("{}@{}:{}", ssh.username, ssh.host, ssh.port))
                .unwrap_or_else(|| "未知链接".to_string()),
            Some(ConnectionLinkKind::Smb) => self
                .smb
                .as_ref()
                .map(SmbLinkConfig::address_label)
                .unwrap_or_else(|| "未知链接".to_string()),
            Some(ConnectionLinkKind::Git) => self
                .git
                .as_ref()
                .map(|git| git.url.clone())
                .unwrap_or_else(|| "未知链接".to_string()),
            Some(ConnectionLinkKind::Svn) => self
                .svn
                .as_ref()
                .map(|svn| svn.url.clone())
                .unwrap_or_else(|| "未知链接".to_string()),
            Some(ConnectionLinkKind::Rdp) => self
                .rdp
                .as_ref()
                .map(RdpLinkConfig::address_label)
                .unwrap_or_else(|| "未知链接".to_string()),
            None => "未知链接".to_string(),
        }
    }

    /// 判断链接是否匹配过滤关键字。
    fn matches_query(&self, query: &str) -> bool {
        if self.name.to_ascii_lowercase().contains(query) {
            return true;
        }
        if let Some(ssh) = &self.ssh
            && (ssh.host.to_ascii_lowercase().contains(query)
                || ssh.username.to_ascii_lowercase().contains(query))
        {
            return true;
        }
        if let Some(smb) = &self.smb {
            return smb.host.to_ascii_lowercase().contains(query)
                || smb.share.to_ascii_lowercase().contains(query)
                || smb.username.to_ascii_lowercase().contains(query)
                || smb
                    .domain
                    .as_deref()
                    .is_some_and(|domain| domain.to_ascii_lowercase().contains(query));
        }
        if let Some(git) = &self.git {
            return git.url.to_ascii_lowercase().contains(query)
                || git
                    .username
                    .as_deref()
                    .is_some_and(|username| username.to_ascii_lowercase().contains(query));
        }
        if let Some(svn) = &self.svn {
            return svn.url.to_ascii_lowercase().contains(query)
                || svn
                    .username
                    .as_deref()
                    .is_some_and(|username| username.to_ascii_lowercase().contains(query));
        }
        if let Some(rdp) = &self.rdp {
            return rdp.host.to_ascii_lowercase().contains(query)
                || rdp.username.to_ascii_lowercase().contains(query)
                || rdp
                    .domain
                    .as_deref()
                    .is_some_and(|domain| domain.to_ascii_lowercase().contains(query));
        }
        false
    }
}

/// 远程链接协议类型，用于树行、窗口模式和点击动作分发。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum ConnectionLinkKind {
    /// SSH shell/SFTP 链接。
    Ssh,
    /// SMB 共享链接。
    Smb,
    /// Git 只读仓库链接。
    Git,
    /// SVN 只读仓库链接。
    Svn,
    /// RDP 远程桌面链接。
    Rdp,
}

/// SSH 链接参数；密码与私钥口令保存到系统凭据库，不进入设置文件。
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct SshLinkConfig {
    /// 远程主机名或 IP。
    pub host: String,
    /// SSH 端口。
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// 登录用户名。
    pub username: String,
    /// 密码鉴权字段；为空时跳过密码登录。
    ///
    /// 该字段只用于读取旧版本遗留的明文配置并由 `ConfigManager` 迁移到凭据库，
    /// 之后一律不再序列化，机密落盘位置由 `secret_store` 统一决定。
    #[serde(default, skip_serializing)]
    pub password: String,
    /// 复用的账号密码凭据；为空时使用本连接内联密码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<ConnectionCredentialId>,
    /// 私钥文件路径；为空时跳过私钥登录。
    #[serde(default)]
    pub private_key_path: Option<String>,
    /// 私钥口令；为空时按无口令私钥处理；序列化语义同 `password`。
    #[serde(default, skip_serializing)]
    pub private_key_passphrase: Option<String>,
}

impl fmt::Debug for SshLinkConfig {
    /// 输出脱敏调试信息；密码和私钥口令永不进入日志或断言失败文本。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SshLinkConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field(
                "password",
                &(!self.password.is_empty()).then_some("<redacted>"),
            )
            .field("private_key_path", &self.private_key_path)
            .field(
                "private_key_passphrase",
                &self.private_key_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl Default for SshLinkConfig {
    /// 构造新增 SSH 链接表单使用的默认值。
    fn default() -> Self {
        Self {
            host: String::new(),
            port: DEFAULT_SSH_PORT,
            username: String::new(),
            credential_id: None,
            password: String::new(),
            private_key_path: None,
            private_key_passphrase: None,
        }
    }
}

impl SshLinkConfig {
    /// 归一化并校验 SSH 配置，确保保存前已经满足第一版连接条件。
    pub(crate) fn normalized_for_save(mut self) -> Result<Self, ConnectionValidationError> {
        self.host = validate_required_text(&self.host, ConnectionValidationError::MissingHost)?;
        self.username =
            validate_required_text(&self.username, ConnectionValidationError::MissingUsername)?;
        if self.port == 0 {
            return Err(ConnectionValidationError::InvalidPort);
        }
        self.private_key_path = normalized_optional_text(self.private_key_path.take());
        self.private_key_passphrase =
            normalized_optional_secret_text(self.private_key_passphrase.take());
        if self.password.is_empty()
            && self.private_key_path.is_none()
            && self.credential_id.is_none()
        {
            return Err(ConnectionValidationError::MissingCredential);
        }
        Ok(self)
    }
}

/// SMB 链接参数；密码按当前产品策略持久化到本地配置文件。
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct SmbLinkConfig {
    /// SMB 服务器主机名或 IP。
    pub host: String,
    /// SMB 端口。
    #[serde(default = "default_smb_port")]
    pub port: u16,
    /// 共享名称，不包含前导斜杠。
    pub share: String,
    /// 打开文件管理时进入的共享内初始目录。
    #[serde(default = "default_smb_initial_dir")]
    pub initial_dir: String,
    /// 域或工作组；为空时按服务器默认处理。
    #[serde(default)]
    pub domain: Option<String>,
    /// 登录用户名。
    pub username: String,
    /// 密码鉴权字段；序列化语义同 SSH 的 `password`，只读旧明文、不再写回。
    #[serde(default, skip_serializing)]
    pub password: String,
    /// 复用的账号密码凭据；为空时使用本连接内联密码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<ConnectionCredentialId>,
}

impl fmt::Debug for SmbLinkConfig {
    /// 输出脱敏调试信息；密码永不进入日志或断言失败文本。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SmbLinkConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("share", &self.share)
            .field("initial_dir", &self.initial_dir)
            .field("domain", &self.domain)
            .field("username", &self.username)
            .field(
                "password",
                &(!self.password.is_empty()).then_some("<redacted>"),
            )
            .finish()
    }
}

impl Default for SmbLinkConfig {
    /// 构造新增 SMB 链接表单使用的默认值。
    fn default() -> Self {
        Self {
            host: String::new(),
            port: DEFAULT_SMB_PORT,
            share: String::new(),
            initial_dir: default_smb_initial_dir(),
            domain: None,
            username: String::new(),
            credential_id: None,
            password: String::new(),
        }
    }
}

impl SmbLinkConfig {
    /// 归一化并校验 SMB 配置，确保保存前已经具备第一版文件管理能力。
    pub(crate) fn normalized_for_save(mut self) -> Result<Self, ConnectionValidationError> {
        self.host = validate_required_text(&self.host, ConnectionValidationError::MissingHost)?;
        if self.port == 0 {
            return Err(ConnectionValidationError::InvalidPort);
        }
        self.share = validate_smb_share_name(&self.share)?;
        self.initial_dir = normalized_smb_initial_dir(&self.initial_dir);
        self.domain = normalized_optional_text(self.domain.take());
        self.username =
            validate_required_text(&self.username, ConnectionValidationError::MissingUsername)?;
        if self.password.is_empty() && self.credential_id.is_none() {
            return Err(ConnectionValidationError::MissingPassword);
        }
        Ok(self)
    }

    /// 返回 SMB 链接在 UI 中展示的地址文案。
    pub(crate) fn address_label(&self) -> String {
        let user = self
            .domain
            .as_deref()
            .filter(|domain| !domain.is_empty())
            .map(|domain| format!("{domain}\\{}", self.username))
            .unwrap_or_else(|| self.username.clone());
        format!("{user}@{}:{}/{}", self.host, self.port, self.share)
    }
}

/// Git 只读仓库链接参数；令牌和私钥口令按现有产品策略持久化到本地配置。
#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct GitLinkConfig {
    /// HTTPS、SSH 或 SCP 风格的远程仓库 URL。
    pub url: String,
    /// HTTPS 或 SSH 用户名；SSH URL 已包含用户名时可以为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// HTTPS 访问令牌；公开仓库或 SSH 仓库为空；只读旧明文、不再写回设置文件。
    #[serde(default, skip_serializing)]
    pub access_token: Option<String>,
    /// SSH 私钥路径；HTTPS 仓库为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<String>,
    /// 加密 SSH 私钥的可选口令；序列化语义同 `access_token`。
    #[serde(default, skip_serializing)]
    pub private_key_passphrase: Option<String>,
}

impl fmt::Debug for GitLinkConfig {
    /// 输出脱敏调试信息，令牌和私钥口令永不进入日志或断言失败文本。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GitLinkConfig")
            .field("url", &self.url)
            .field("username", &self.username)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "<redacted>"),
            )
            .field("private_key_path", &self.private_key_path)
            .field(
                "private_key_passphrase",
                &self.private_key_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl GitLinkConfig {
    /// 归一化并校验 Git URL 与对应鉴权字段。
    pub(crate) fn normalized_for_save(mut self) -> Result<Self, ConnectionValidationError> {
        self.url = validate_required_text(&self.url, ConnectionValidationError::MissingUrl)?;
        self.username = normalized_optional_text(self.username.take());
        self.access_token = normalized_optional_secret_text(self.access_token.take());
        self.private_key_path = normalized_optional_text(self.private_key_path.take());
        self.private_key_passphrase =
            normalized_optional_secret_text(self.private_key_passphrase.take());

        match git_url_kind(&self.url)? {
            RepositoryUrlKind::Password { embedded_username } => {
                if self.private_key_path.is_some() || self.private_key_passphrase.is_some() {
                    return Err(ConnectionValidationError::UnexpectedSshCredential);
                }
                let has_username = self.username.is_some() || embedded_username;
                if has_username != self.access_token.is_some() {
                    return Err(ConnectionValidationError::IncompleteHttpCredential);
                }
            }
            RepositoryUrlKind::Ssh { embedded_username } => {
                if self.access_token.is_some() {
                    return Err(ConnectionValidationError::UnexpectedHttpCredential);
                }
                if !embedded_username && self.username.is_none() {
                    return Err(ConnectionValidationError::MissingUsername);
                }
                if self.private_key_path.is_none() {
                    return Err(ConnectionValidationError::MissingPrivateKey);
                }
            }
        }
        Ok(self)
    }
}

/// SVN 只读仓库链接参数；密码和私钥口令按现有产品策略持久化到本地配置。
#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct SvnLinkConfig {
    /// `http(s)://`、`svn://` 或 `svn+ssh://` 仓库 URL；该位置同时作为浏览根目录。
    pub url: String,
    /// SVN 或 SSH 用户名；URL 已包含 SSH 用户名时可以为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// HTTP(S)/`svn://` 仓库密码或 `svn+ssh://` SSH 密码；只读旧明文、不再写回设置文件。
    #[serde(default, skip_serializing)]
    pub password: Option<String>,
    /// 复用的账号密码凭据；为空时使用本连接内联密码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<ConnectionCredentialId>,
    /// `svn+ssh://` SSH 私钥路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<String>,
    /// 加密 SSH 私钥的可选口令；序列化语义同 `password`。
    #[serde(default, skip_serializing)]
    pub private_key_passphrase: Option<String>,
}

impl fmt::Debug for SvnLinkConfig {
    /// 输出脱敏调试信息，密码和私钥口令只显示占位符。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SvnLinkConfig")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("private_key_path", &self.private_key_path)
            .field(
                "private_key_passphrase",
                &self.private_key_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl SvnLinkConfig {
    /// 归一化并校验 SVN URL 与协议对应的鉴权字段。
    pub(crate) fn normalized_for_save(mut self) -> Result<Self, ConnectionValidationError> {
        self.url = validate_required_text(&self.url, ConnectionValidationError::MissingUrl)?;
        self.username = normalized_optional_text(self.username.take());
        self.password = normalized_optional_secret_text(self.password.take());
        self.private_key_path = normalized_optional_text(self.private_key_path.take());
        self.private_key_passphrase =
            normalized_optional_secret_text(self.private_key_passphrase.take());

        match svn_url_kind(&self.url)? {
            RepositoryUrlKind::Password { embedded_username } => {
                // HTTP(S)/svn:// 允许匿名；一旦 URL 或表单提供用户名，就必须同时提供密码或共用凭据。
                let has_username = embedded_username || self.username.is_some();
                if has_username && self.password.is_none() && self.credential_id.is_none() {
                    return Err(ConnectionValidationError::IncompletePasswordCredential);
                }
                if !has_username && self.credential_id.is_some() {
                    return Err(ConnectionValidationError::MissingUsername);
                }
            }
            RepositoryUrlKind::Ssh {
                embedded_username: false,
            } if self.username.is_none() => {
                return Err(ConnectionValidationError::MissingUsername);
            }
            RepositoryUrlKind::Ssh { .. } => {
                if self.password.is_none()
                    && self.private_key_path.is_none()
                    && self.credential_id.is_none()
                {
                    return Err(ConnectionValidationError::MissingCredential);
                }
            }
        }
        if !self.url.to_ascii_lowercase().starts_with("svn+ssh://")
            && (self.private_key_path.is_some() || self.private_key_passphrase.is_some())
        {
            return Err(ConnectionValidationError::UnexpectedSshCredential);
        }
        if (self.password.is_some() || self.credential_id.is_some())
            && self.private_key_path.is_some()
        {
            return Err(ConnectionValidationError::ConflictingSshCredential);
        }
        Ok(self)
    }
}

/// RDP 远程桌面链接参数。
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct RdpLinkConfig {
    /// RDP 服务器主机名或 IP。
    pub host: String,
    /// RDP 端口。
    #[serde(default = "default_rdp_port")]
    pub port: u16,
    /// 登录用户名。
    pub username: String,
    /// Windows 域；本地账号或工作组账号可留空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// 登录密码；只从凭据库或旧明文配置读取，不写回设置文件。
    #[serde(default, skip_serializing)]
    pub password: String,
    /// 复用的账号密码凭据；为空时使用本连接内联密码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<ConnectionCredentialId>,
    /// 请求的远程桌面宽度；为空时使用默认值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_width: Option<u16>,
    /// 请求的远程桌面高度；为空时使用默认值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_height: Option<u16>,
    /// 用户显式确认的证书例外，限定到本链接的地址和指纹。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_certificate: Option<RdpCertificateTrust>,
}

impl Default for RdpLinkConfig {
    /// 构造空 RDP 配置；端口使用协议默认值，避免表单外调用得到无效端口。
    fn default() -> Self {
        Self {
            host: String::new(),
            port: DEFAULT_RDP_PORT,
            username: String::new(),
            domain: None,
            password: String::new(),
            credential_id: None,
            desktop_width: None,
            desktop_height: None,
            trusted_certificate: None,
        }
    }
}

impl fmt::Debug for RdpLinkConfig {
    /// 输出脱敏调试信息，密码只显示占位符。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RdpLinkConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("domain", &self.domain)
            .field(
                "password",
                &(!self.password.is_empty()).then_some("<redacted>"),
            )
            .field("credential_id", &self.credential_id)
            .field("desktop_width", &self.desktop_width)
            .field("desktop_height", &self.desktop_height)
            .field("trusted_certificate", &self.trusted_certificate)
            .finish()
    }
}

impl RdpLinkConfig {
    /// 归一化并校验 RDP 主机、端口、用户名和桌面尺寸。
    pub(crate) fn normalized_for_save(mut self) -> Result<Self, ConnectionValidationError> {
        self.host = validate_required_text(&self.host, ConnectionValidationError::MissingHost)?;
        if self.port == 0 {
            return Err(ConnectionValidationError::InvalidPort);
        }
        self.username =
            validate_required_text(&self.username, ConnectionValidationError::MissingUsername)?;
        self.domain = normalized_optional_text(self.domain.take());
        self.password = normalized_optional_secret_text(Some(self.password)).unwrap_or_default();
        if self.credential_id.is_none() && self.password.is_empty() {
            return Err(ConnectionValidationError::MissingPassword);
        }
        self.desktop_width = Some(
            self.desktop_width
                .unwrap_or(DEFAULT_RDP_DESKTOP_WIDTH)
                .clamp(640, 7680),
        );
        self.desktop_height = Some(
            self.desktop_height
                .unwrap_or(DEFAULT_RDP_DESKTOP_HEIGHT)
                .clamp(480, 4320),
        );
        self.retain_matching_certificate();
        Ok(self)
    }

    /// 修改端点或读取损坏的记录时撤销例外；后续连接重新执行严格校验。
    fn retain_matching_certificate(&mut self) {
        if self
            .trusted_certificate
            .as_ref()
            .is_some_and(|trust| !trust.matches_endpoint(&self.host, self.port))
        {
            self.trusted_certificate = None;
        }
    }

    /// 返回状态栏和连接树可展示的 RDP 地址；存在域时使用 `DOMAIN\\user` 形式。
    pub(crate) fn address_label(&self) -> String {
        let username = self
            .domain
            .as_deref()
            .map(str::trim)
            .filter(|domain| !domain.is_empty())
            .map(|domain| format!("{domain}\\{}", self.username))
            .unwrap_or_else(|| self.username.clone());
        format!("{username}@{}:{}", self.host, self.port)
    }
}

/// 用户确认可信的 SSH 主机指纹。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct TrustedHostKeyConfig {
    /// 远程主机名或 IP。
    pub host: String,
    /// SSH 端口。
    pub port: u16,
    /// 格式化后的 SHA256 指纹，例如 `SHA256:xxxx`。
    pub fingerprint: String,
}

/// 用户针对某个 SVN 链接确认的证书例外；仅保存指纹和可接受的校验错误，不保存证书原文。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct TrustedSvnCertificateConfig {
    /// 作出信任确认时所属的链接 ID，不能在其他链接复用。
    pub link_id: ConnectionNodeId,
    /// HTTPS 服务端点、证书指纹和已明确确认的校验错误。
    pub certificate: SvnCertificateTrust,
}

/// 链接目录树的一行可见节点。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ConnectionTreeRow {
    /// 节点 ID。
    pub id: ConnectionNodeId,
    /// 父目录 ID。
    pub parent_id: Option<ConnectionNodeId>,
    /// 当前行缩进层级。
    pub depth: usize,
    /// 当前行展示名称。
    pub label: String,
    /// 链接悬浮提示；目录节点为空，SSH 链接展示用户名、主机和端口。
    pub tooltip: Option<String>,
    /// 当前行节点类型。
    pub kind: ConnectionTreeRowKind,
    /// 目录是否展开；链接始终为 false。
    pub expanded: bool,
    /// 当前节点是否存在子节点。
    pub has_children: bool,
    /// 当前节点是否为 UI 选中状态。
    pub is_selected: bool,
    /// 当前节点之后是否还有同级节点，用于绘制目录连线。
    pub has_next_sibling: bool,
    /// 需要向下延伸竖线的祖先层级。
    pub ancestor_continuation_levels: Vec<usize>,
}

/// 链接目录树节点类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionTreeRowKind {
    /// 可展开目录节点。
    Directory,
    /// SSH 链接叶子节点。
    SshLink,
    /// SMB 链接叶子节点。
    SmbLink,
    /// Git 仓库链接叶子节点。
    GitLink,
    /// SVN 仓库链接叶子节点。
    SvnLink,
    /// RDP 远程桌面链接叶子节点。
    RdpLink,
}

/// 删除连接节点后的节点类型，用于应用层展示差异化提示。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnectionDeletedNodeKind {
    /// 被删除的是目录。
    Directory,
    /// 被删除的是 SSH 链接。
    SshLink,
    /// 被删除的是 SMB 链接。
    SmbLink,
    /// 被删除的是 Git 链接。
    GitLink,
    /// 被删除的是 SVN 链接。
    SvnLink,
    /// 被删除的是 RDP 链接。
    RdpLink,
    /// 被删除的是协议缺失的损坏链接。
    UnknownLink,
}

impl From<ConnectionLinkKind> for ConnectionDeletedNodeKind {
    /// 将链接协议映射为删除结果类型，供应用层展示差异化提示。
    fn from(value: ConnectionLinkKind) -> Self {
        match value {
            ConnectionLinkKind::Ssh => Self::SshLink,
            ConnectionLinkKind::Smb => Self::SmbLink,
            ConnectionLinkKind::Git => Self::GitLink,
            ConnectionLinkKind::Svn => Self::SvnLink,
            ConnectionLinkKind::Rdp => Self::RdpLink,
        }
    }
}

/// 创建或保存连接配置时的校验错误。
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub(crate) enum ConnectionValidationError {
    /// 节点名称为空。
    #[error("名称不能为空")]
    MissingName,
    /// SSH 主机为空。
    #[error("主机不能为空")]
    MissingHost,
    /// SSH 用户名为空。
    #[error("用户名不能为空")]
    MissingUsername,
    /// SMB 共享名为空。
    #[error("共享名称不能为空")]
    MissingShare,
    /// SSH 端口非法。
    #[error("端口必须在 1 到 65535 之间")]
    InvalidPort,
    /// 未填写任何支持的鉴权凭据。
    #[error("请填写密码或私钥路径")]
    MissingCredential,
    /// SMB 密码为空。
    #[error("密码不能为空")]
    MissingPassword,
    /// Git/SVN 仓库 URL 为空。
    #[error("仓库 URL 不能为空")]
    MissingUrl,
    /// 仓库 URL 协议不在当前内置客户端支持范围内。
    #[error("不支持该仓库 URL；Git 支持 HTTPS/SSH，SVN 支持 HTTP/HTTPS/svn/svn+ssh")]
    UnsupportedRepositoryUrl,
    /// URL 在 authority 中携带密码，可能被日志或提示意外暴露。
    #[error("仓库 URL 不能内嵌密码，请使用独立凭据字段")]
    EmbeddedUrlPassword,
    /// SVN 证书指纹、主机或端口无效。
    #[error("SVN 证书信任记录无效，请重新确认服务端证书")]
    InvalidSvnCertificateTrust,
    /// 证书确认不能用于其他链接类型或不同 HTTPS 服务端点。
    #[error("SVN 证书与当前链接的 HTTPS 主机或端口不匹配，请重新连接并确认")]
    SvnCertificateEndpointMismatch,
    /// RDP 证书指纹或允许的异常无效。
    #[error("RDP 证书信任记录无效，请重新确认服务端证书")]
    InvalidRdpCertificateTrust,
    /// 旧证书确认不能用于修改后的 RDP 连接地址。
    #[error("RDP 证书与当前链接的主机或端口不匹配，请重新连接并确认")]
    RdpCertificateEndpointMismatch,
    /// HTTPS 用户名与令牌未成对填写。
    #[error("HTTPS 用户名与访问令牌必须同时填写或同时留空")]
    IncompleteHttpCredential,
    /// SVN 用户名与密码未成对填写。
    #[error("用户名与密码必须同时填写或同时留空")]
    IncompletePasswordCredential,
    /// SSH 仓库未提供私钥。
    #[error("SSH Git 链接必须填写私钥路径")]
    MissingPrivateKey,
    /// 当前 URL 不是 SSH 协议却填写了 SSH 私钥字段。
    #[error("当前仓库 URL 不能使用 SSH 私钥")]
    UnexpectedSshCredential,
    /// 当前 URL 是 SSH 协议却填写了 HTTPS 令牌。
    #[error("SSH 仓库不能使用 HTTPS 访问令牌")]
    UnexpectedHttpCredential,
    /// SVN SSH 同时配置密码和私钥，无法确定使用哪种方式。
    #[error("SVN SSH 密码和私钥只能选择一种")]
    ConflictingSshCredential,
    /// 父目录不存在。
    #[error("父目录不存在")]
    ParentNotFound,
    /// 待编辑或删除的节点不存在。
    #[error("连接节点不存在")]
    NodeNotFound,
    /// 非空目录不能删除。
    #[error("目录不为空，不能删除")]
    DirectoryNotEmpty,
    /// 同级目录或链接重名。
    #[error("同一目录下已存在同名目录或链接")]
    DuplicateName,
    /// 连接引用的共用凭据不存在。
    #[error("连接凭据不存在，请重新选择凭据")]
    CredentialNotFound,
    /// 共用凭据不允许用于当前连接协议。
    #[error("该凭据不适用于当前连接协议")]
    CredentialProtocolMismatch,
    /// 凭据仍被连接引用，删除会导致这些连接失去密码。
    #[error("该凭据仍被 {0} 个连接使用，请先更换这些连接的凭据")]
    CredentialInUse(usize),
    /// 凭据没有选择任何适用协议。
    #[error("请至少选择一种适用协议")]
    MissingCredentialProtocol,
    /// 新建凭据时密码为空。
    #[error("凭据密码不能为空")]
    MissingCredentialPassword,
    /// 凭据名称重复。
    #[error("已存在同名凭据")]
    DuplicateCredentialName,
}

/// 子节点引用，避免构建可见行时复制完整配置。
#[derive(Clone, Copy, Debug)]
enum ConnectionChildRef {
    /// 目录子节点。
    Directory(ConnectionNodeId),
    /// SSH 链接子节点。
    Link(ConnectionNodeId),
}

impl ConnectionChildRef {
    /// 返回子节点 ID。
    fn id(self) -> ConnectionNodeId {
        match self {
            Self::Directory(id) | Self::Link(id) => id,
        }
    }
}

/// 默认下一个节点 ID，从 1 开始便于 `0` 保留给无效值。
fn default_next_connection_id() -> ConnectionNodeId {
    1
}

/// 默认凭据 ID 从 1 开始，避免 0 被误认为未设置。
fn default_next_credential_id() -> ConnectionCredentialId {
    1
}

/// 凭据 ID 仍为默认值时无需写入设置文件。
fn is_default_next_credential_id(value: &ConnectionCredentialId) -> bool {
    *value == default_next_credential_id()
}

/// 默认目录展开状态；新建目录展开以便立即展示其子项。
fn default_expanded() -> bool {
    true
}

/// 返回 SSH 默认端口。
fn default_ssh_port() -> u16 {
    DEFAULT_SSH_PORT
}

/// 返回 SMB 默认端口。
fn default_smb_port() -> u16 {
    DEFAULT_SMB_PORT
}

/// 返回 RDP 默认端口。
fn default_rdp_port() -> u16 {
    DEFAULT_RDP_PORT
}

/// 返回 SMB 共享内默认初始目录。
fn default_smb_initial_dir() -> String {
    "/".to_string()
}

/// 校验节点名称并返回去除首尾空白后的文本。
fn validate_node_name(name: &str) -> Result<String, ConnectionValidationError> {
    validate_required_text(name, ConnectionValidationError::MissingName)
}

/// 校验 SMB 共享名称，第一版不接受包含路径分隔符的跨共享写法。
fn validate_smb_share_name(value: &str) -> Result<String, ConnectionValidationError> {
    let share = normalized_smb_share_name(value);
    if share.is_empty() {
        return Err(ConnectionValidationError::MissingShare);
    }
    if share.contains('/') || share.contains('\\') {
        return Err(ConnectionValidationError::MissingShare);
    }
    Ok(share)
}

/// 归一化 SMB 共享名称。
fn normalized_smb_share_name(value: &str) -> String {
    value
        .trim()
        .trim_matches('/')
        .trim_matches('\\')
        .to_string()
}

/// 归一化 SMB 共享内目录，统一使用类 Unix 路径便于 UI 地址栏复用。
pub(crate) fn normalized_smb_initial_dir(value: &str) -> String {
    let mut path = value.trim().replace('\\', "/");
    if path.is_empty() {
        return default_smb_initial_dir();
    }
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    while path.contains("//") {
        path = path.replace("//", "/");
    }
    if path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    path
}

/// 尝试把输入解析为 SMB UNC 地址，返回 `(主机, 共享名, 共享内初始目录)`。
///
/// 支持 `\\host\share[\path...]`、`//host/share[/path...]`、`smb://host/share/path`
/// 三种前缀；非 UNC 形式（无前缀）或段数不足（缺共享名）时返回 `None`，由调用方
/// 回退到分别填写的主机/共享名/初始目录字段。解析出的共享名为单段路径组件，
/// 不含分隔符，能通过 [`validate_smb_share_name`]；初始目录已是 `/` 前缀的类 Unix 路径。
pub(crate) fn parse_smb_unc_address(value: &str) -> Option<(String, String, String)> {
    let trimmed = value.trim();
    let body = trimmed
        .strip_prefix(r"\\")
        .or_else(|| trimmed.strip_prefix("//"))
        .or_else(|| trimmed.strip_prefix("smb://"))
        .or_else(|| trimmed.strip_prefix("SMB://"))?;
    let segments: Vec<&str> = body
        .split(['\\', '/'])
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 2 {
        return None;
    }
    let host = segments[0].to_string();
    let share = segments[1].to_string();
    let initial_dir = if segments.len() > 2 {
        format!("/{}", segments[2..].join("/"))
    } else {
        "/".to_string()
    };
    Some((host, share, initial_dir))
}

/// 仓库 URL 的鉴权类别；密码类用于 HTTPS Git 或 HTTP(S)/svn:// SVN，SSH 类用于内置 SSH 传输。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RepositoryUrlKind {
    /// 使用匿名或用户名/密码（令牌）鉴权。
    Password {
        /// URL 本身是否已经携带用户名。
        embedded_username: bool,
    },
    /// 使用 SSH 用户名和私钥/密码鉴权。
    Ssh {
        /// URL 本身是否已经携带用户名。
        embedded_username: bool,
    },
}

/// 校验 Git URL，只接受 HTTPS、标准 SSH 和 SCP 风格 SSH 地址。
fn git_url_kind(value: &str) -> Result<RepositoryUrlKind, ConnectionValidationError> {
    let trimmed = value.trim();
    if trimmed.to_ascii_lowercase().starts_with("https://") {
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| ConnectionValidationError::UnsupportedRepositoryUrl)?;
        if parsed.password().is_some() {
            return Err(ConnectionValidationError::EmbeddedUrlPassword);
        }
        if parsed.host_str().is_none() {
            return Err(ConnectionValidationError::UnsupportedRepositoryUrl);
        }
        return Ok(RepositoryUrlKind::Password {
            embedded_username: !parsed.username().is_empty(),
        });
    }
    if trimmed.to_ascii_lowercase().starts_with("ssh://") {
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| ConnectionValidationError::UnsupportedRepositoryUrl)?;
        if parsed.password().is_some() {
            return Err(ConnectionValidationError::EmbeddedUrlPassword);
        }
        if parsed.host_str().is_none() {
            return Err(ConnectionValidationError::UnsupportedRepositoryUrl);
        }
        return Ok(RepositoryUrlKind::Ssh {
            embedded_username: !parsed.username().is_empty(),
        });
    }

    // SCP 风格地址要求 `用户@主机:路径` 三部分齐全；普通本地路径和 file:// 被明确拒绝。
    let Some((account, repository_path)) = trimmed.split_once(':') else {
        return Err(ConnectionValidationError::UnsupportedRepositoryUrl);
    };
    let Some((username, host)) = account.rsplit_once('@') else {
        return Err(ConnectionValidationError::UnsupportedRepositoryUrl);
    };
    if username.is_empty() || host.is_empty() || repository_path.is_empty() {
        return Err(ConnectionValidationError::UnsupportedRepositoryUrl);
    }
    Ok(RepositoryUrlKind::Ssh {
        embedded_username: true,
    })
}

/// 校验 SVN URL，接受 HTTP(S)、svn 与 svn+ssh，并拒绝 URL 内嵌密码、查询或片段。
fn svn_url_kind(value: &str) -> Result<RepositoryUrlKind, ConnectionValidationError> {
    let parsed = url::Url::parse(value.trim())
        .map_err(|_| ConnectionValidationError::UnsupportedRepositoryUrl)?;
    if parsed.password().is_some() {
        return Err(ConnectionValidationError::EmbeddedUrlPassword);
    }
    if parsed.host_str().is_none() || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ConnectionValidationError::UnsupportedRepositoryUrl);
    }
    match parsed.scheme().to_ascii_lowercase().as_str() {
        "http" | "https" | "svn" => Ok(RepositoryUrlKind::Password {
            embedded_username: !parsed.username().is_empty(),
        }),
        "svn+ssh" => Ok(RepositoryUrlKind::Ssh {
            embedded_username: !parsed.username().is_empty(),
        }),
        _ => Err(ConnectionValidationError::UnsupportedRepositoryUrl),
    }
}

/// 校验必填文本字段。
fn validate_required_text(
    value: &str,
    error: ConnectionValidationError,
) -> Result<String, ConnectionValidationError> {
    let normalized = normalized_required_text(value);
    if normalized.is_empty() {
        Err(error)
    } else {
        Ok(normalized)
    }
}

/// 归一化必填文本字段，统一去除首尾空白。
fn normalized_required_text(value: &str) -> String {
    value.trim().to_string()
}

/// 归一化可选文本字段，空字符串保存为 `None`。
fn normalized_optional_text(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim().to_string();
        (!value.is_empty()).then_some(value)
    })
}

/// 归一化可选敏感文本字段；只把真正空字符串保存为 `None`，避免改写用户凭据。
fn normalized_optional_secret_text(value: Option<String>) -> Option<String> {
    value.and_then(|value| (!value.is_empty()).then_some(value))
}

/// 归一化凭据适用协议：只保留 SSH/SMB/SVN，去重排序并拒绝空集合。
fn normalized_credential_protocols(
    mut protocols: Vec<ConnectionLinkKind>,
) -> Result<Vec<ConnectionLinkKind>, ConnectionValidationError> {
    protocols.retain(|protocol| {
        matches!(
            protocol,
            ConnectionLinkKind::Ssh
                | ConnectionLinkKind::Smb
                | ConnectionLinkKind::Svn
                | ConnectionLinkKind::Rdp
        )
    });
    protocols.sort_by_key(|protocol| match protocol {
        ConnectionLinkKind::Ssh => 0,
        ConnectionLinkKind::Smb => 1,
        ConnectionLinkKind::Svn => 2,
        ConnectionLinkKind::Git => 3,
        ConnectionLinkKind::Rdp => 4,
    });
    protocols.dedup();
    if protocols.is_empty() {
        return Err(ConnectionValidationError::MissingCredentialProtocol);
    }
    Ok(protocols)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::svn_tls::SvnCertificateFailure;

    /// 构造不含机密、仅用于证书信任范围测试的 SVN 链接。
    fn add_certificate_test_link(config: &mut ConnectionConfig, name: &str, url: &str) -> usize {
        config
            .add_svn_link(
                None,
                name,
                SvnLinkConfig {
                    url: url.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap()
    }

    /// 指纹仅用于配置格式校验，无需保存真实证书或测试私钥。
    fn certificate_test_trust() -> SvnCertificateTrust {
        SvnCertificateTrust {
            host: "example.com".to_owned(),
            port: 443,
            fingerprint: format!("SHA256:{}", "a".repeat(64)),
            allowed_failures: vec![
                SvnCertificateFailure::UnknownIssuer,
                SvnCertificateFailure::NameMismatch,
            ],
        }
    }

    /// 同一端点的其他链接、不同端口和 HTTP 地址都不能复用信任确认。
    #[test]
    fn svn_certificate_trust_is_scoped_to_link_and_https_origin() {
        let mut config = ConnectionConfig::default();
        let link_id = add_certificate_test_link(&mut config, "仓库", "https://example.com/svn");
        let other_id =
            add_certificate_test_link(&mut config, "其他仓库", "https://example.com/other");
        let certificate = certificate_test_trust();
        config
            .trust_svn_certificate(link_id, certificate.clone())
            .unwrap();

        assert_eq!(
            config.trusted_svn_certificate(link_id, "https://EXAMPLE.com:443/another/path"),
            Some(&certificate)
        );
        assert!(
            config
                .trusted_svn_certificate(other_id, "https://example.com/other")
                .is_none()
        );
        for url in [
            "https://other.example.com/svn",
            "https://example.com:8443/svn",
            "http://example.com/svn",
            "svn://example.com/svn",
            "invalid",
        ] {
            assert!(config.trusted_svn_certificate(link_id, url).is_none());
        }
    }

    /// 无效记录必须显式拒绝；拒绝后仍保留之前确认的证书。
    #[test]
    fn invalid_svn_certificate_trust_does_not_replace_existing_record() {
        let mut config = ConnectionConfig::default();
        let link_id = add_certificate_test_link(&mut config, "仓库", "https://example.com/svn");
        let certificate = certificate_test_trust();
        config
            .trust_svn_certificate(link_id, certificate.clone())
            .unwrap();
        let mut invalid = certificate.clone();
        invalid.fingerprint = "SHA256:invalid".to_owned();
        assert_eq!(
            config.trust_svn_certificate(link_id, invalid),
            Err(ConnectionValidationError::InvalidSvnCertificateTrust)
        );
        let mut invalid = certificate.clone();
        invalid.port = 0;
        assert_eq!(
            config.trust_svn_certificate(link_id, invalid),
            Err(ConnectionValidationError::InvalidSvnCertificateTrust)
        );
        let mut different = certificate.clone();
        different.host = "other.example.com".to_owned();
        assert_eq!(
            config.trust_svn_certificate(link_id, different),
            Err(ConnectionValidationError::SvnCertificateEndpointMismatch)
        );
        assert_eq!(
            config.trust_svn_certificate(usize::MAX, certificate.clone()),
            Err(ConnectionValidationError::NodeNotFound)
        );
        assert_eq!(
            config.trusted_svn_certificate(link_id, "https://example.com/svn"),
            Some(&certificate)
        );
    }

    /// 用户重新确认新证书后，同一链接只保留一条新记录。
    #[test]
    fn confirmed_svn_certificate_replaces_previous_record() {
        let mut config = ConnectionConfig::default();
        let link_id = add_certificate_test_link(&mut config, "仓库", "https://example.com/svn");
        config
            .trust_svn_certificate(link_id, certificate_test_trust())
            .unwrap();
        let mut replacement = certificate_test_trust();
        replacement.fingerprint = format!("SHA256:{}", "b".repeat(64));
        replacement.allowed_failures.clear();
        config
            .trust_svn_certificate(link_id, replacement.clone())
            .unwrap();
        assert_eq!(config.trusted_svn_certificates.len(), 1);
        assert_eq!(
            config.trusted_svn_certificate(link_id, "https://example.com/svn"),
            Some(&replacement)
        );
    }

    /// 同端点修改路径保留确认，修改主机、端口或协议后清除确认。
    #[test]
    fn svn_certificate_trust_tracks_endpoint_changes() {
        for changed_url in [
            "https://other.example.com/svn",
            "https://example.com:8443/svn",
            "http://example.com/svn",
            "svn://example.com/svn",
        ] {
            let mut config = ConnectionConfig::default();
            let link_id = add_certificate_test_link(&mut config, "仓库", "https://example.com/svn");
            config
                .trust_svn_certificate(link_id, certificate_test_trust())
                .unwrap();
            config
                .update_svn_link(
                    link_id,
                    "仓库",
                    SvnLinkConfig {
                        url: "https://EXAMPLE.com:443/other".to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(config.trusted_svn_certificates.len(), 1);
            config
                .update_svn_link(
                    link_id,
                    "仓库",
                    SvnLinkConfig {
                        url: changed_url.to_owned(),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert!(config.trusted_svn_certificates.is_empty());
            assert_eq!(
                config.trust_svn_certificate(link_id, certificate_test_trust()),
                Err(ConnectionValidationError::SvnCertificateEndpointMismatch)
            );
        }
    }

    /// 删除链接或切换到 Git 协议后，不允许遗留 SVN 证书确认。
    #[test]
    fn removing_svn_link_or_changing_protocol_clears_certificate_trust() {
        let mut config = ConnectionConfig::default();
        let link_id = add_certificate_test_link(&mut config, "仓库", "https://example.com/svn");
        config
            .trust_svn_certificate(link_id, certificate_test_trust())
            .unwrap();
        let mut removed = config.clone();
        removed.delete_node(link_id).unwrap();
        assert!(removed.trusted_svn_certificates.is_empty());
        config
            .update_git_link(
                link_id,
                "仓库",
                GitLinkConfig {
                    url: "https://example.com/repo.git".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(config.trusted_svn_certificates.is_empty());
        assert_eq!(
            config.trust_svn_certificate(link_id, certificate_test_trust()),
            Err(ConnectionValidationError::SvnCertificateEndpointMismatch)
        );
    }

    /// 外部编辑设置造成的孤立、重复、错端点、坏格式记录均不能参与证书校验。
    #[test]
    fn normalized_removes_ambiguous_or_invalid_svn_certificate_records() {
        let mut config = ConnectionConfig::default();
        let valid_id = add_certificate_test_link(&mut config, "有效", "https://example.com/svn");
        let duplicate_id =
            add_certificate_test_link(&mut config, "重复", "https://example.com/svn");
        let invalid_id = add_certificate_test_link(&mut config, "无效", "https://example.com/svn");
        let changed_id = add_certificate_test_link(&mut config, "已变更", "http://example.com/svn");
        for link_id in [
            valid_id,
            duplicate_id,
            duplicate_id,
            invalid_id,
            changed_id,
            usize::MAX,
        ] {
            let mut certificate = certificate_test_trust();
            if link_id == invalid_id {
                certificate.fingerprint.clear();
            }
            config
                .trusted_svn_certificates
                .push(TrustedSvnCertificateConfig {
                    link_id,
                    certificate,
                });
        }
        assert!(
            config
                .trusted_svn_certificate(duplicate_id, "https://example.com/svn")
                .is_none()
        );
        let normalized = config.normalized();
        assert_eq!(normalized.trusted_svn_certificates.len(), 1);
        assert_eq!(normalized.trusted_svn_certificates[0].link_id, valid_id);
    }

    /// 构造含有两层目录和一个 SSH 链接的测试配置。
    fn sample_config() -> ConnectionConfig {
        let mut config = ConnectionConfig::default();
        let root = config.add_directory(None, "生产环境").unwrap();
        let app = config.add_directory(Some(root), "应用服务器").unwrap();
        config
            .add_ssh_link(
                Some(app),
                "app-01",
                SshLinkConfig {
                    host: "10.0.0.1".to_string(),
                    port: 22,
                    username: "deploy".to_string(),
                    credential_id: None,
                    password: "secret".to_string(),
                    private_key_path: None,
                    private_key_passphrase: None,
                },
            )
            .unwrap();
        config
    }

    /// 验证根目录和子目录创建时会分配稳定父子关系。
    #[test]
    fn add_directory_assigns_parent_and_unique_ids() {
        let mut config = ConnectionConfig::default();

        let root = config.add_directory(None, "根目录").unwrap();
        let child = config.add_directory(Some(root), "子目录").unwrap();

        assert_ne!(root, child);
        assert_eq!(config.directory(child).unwrap().parent_id, Some(root));
    }

    /// 验证新增链接会使用当前目录作为父目录，选中链接时使用链接的父目录。
    #[test]
    fn parent_for_new_link_uses_selected_directory_or_link_parent() {
        let config = sample_config();
        let directory_id = config
            .directories
            .iter()
            .find(|directory| directory.name == "应用服务器")
            .unwrap()
            .id;
        let link_id = config.links[0].id;

        assert_eq!(
            config.parent_for_new_link(Some(directory_id)),
            Some(directory_id)
        );
        assert_eq!(
            config.parent_for_new_link(Some(link_id)),
            Some(directory_id)
        );
        assert_eq!(config.parent_for_new_link(None), None);
    }

    /// 验证新增目录只在选中目录时创建子目录，选中链接时回到根层级。
    #[test]
    fn parent_for_new_directory_only_uses_selected_directory() {
        let config = sample_config();
        let directory_id = config
            .directories
            .iter()
            .find(|directory| directory.name == "应用服务器")
            .unwrap()
            .id;
        let link_id = config.links[0].id;

        assert_eq!(
            config.parent_for_new_directory(Some(directory_id)),
            Some(directory_id)
        );
        assert_eq!(config.parent_for_new_directory(Some(link_id)), None);
        assert_eq!(config.parent_for_new_directory(None), None);
    }

    /// 验证过滤结果会保留命中链接的祖先目录。
    #[test]
    fn visible_rows_filter_keeps_ancestors() {
        let config = sample_config();

        let rows = config.visible_rows("app-01", None);
        let labels = rows
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>();

        assert_eq!(labels, vec!["生产环境", "应用服务器", "app-01"]);
    }

    /// 验证 SSH 链接行会携带远程地址悬浮提示，目录行不展示连接提示。
    #[test]
    fn visible_rows_include_ssh_link_tooltip() {
        let config = sample_config();

        let rows = config.visible_rows("", None);
        let directory_row = rows
            .iter()
            .find(|row| row.label == "生产环境")
            .expect("应存在目录行");
        let link_row = rows
            .iter()
            .find(|row| row.label == "app-01")
            .expect("应存在链接行");

        assert_eq!(directory_row.tooltip, None);
        assert_eq!(link_row.tooltip.as_deref(), Some("deploy@10.0.0.1:22"));
    }

    /// 验证树连线延续层级与日志目录树同口径：根目录不向一级子节点传递延续线，
    /// 非根目录有后续兄弟时按自身竖线位置（depth - 1）传递，分类末节点才能闭合。
    #[test]
    fn visible_rows_continuation_levels_match_log_tree_semantics() {
        let mut config = ConnectionConfig::default();
        let root_a = config.add_directory(None, "环境A").unwrap();
        config.add_directory(None, "环境B").unwrap();
        config
            .add_ssh_link(
                Some(root_a),
                "a1",
                SshLinkConfig {
                    host: "10.0.0.1".to_string(),
                    port: 22,
                    username: "deploy".to_string(),
                    credential_id: None,
                    password: "secret".to_string(),
                    private_key_path: None,
                    private_key_passphrase: None,
                },
            )
            .unwrap();
        let sub = config.add_directory(Some(root_a), "子目录").unwrap();
        config
            .add_ssh_link(
                Some(sub),
                "s1",
                SshLinkConfig {
                    host: "10.0.0.2".to_string(),
                    port: 22,
                    username: "deploy".to_string(),
                    credential_id: None,
                    password: "secret".to_string(),
                    private_key_path: None,
                    private_key_passphrase: None,
                },
            )
            .unwrap();
        config.add_directory(Some(root_a), "子目录2").unwrap();

        let rows = config.visible_rows("", None);
        let row = |label: &str| {
            rows.iter()
                .find(|row| row.label == label)
                .unwrap_or_else(|| panic!("应存在 {label} 行"))
        };

        // 根目录即使有后续兄弟也不向一级子节点传递延续线：
        // 一级分支线与根级竖线同位，重复传递会让分类下最后一个节点竖线穿透分支。
        assert!(row("a1").ancestor_continuation_levels.is_empty());
        assert!(row("子目录").ancestor_continuation_levels.is_empty());
        // 非根目录有后续兄弟时，按自身竖线位置（depth - 1 = 0）向子级传递延续线。
        assert_eq!(row("s1").ancestor_continuation_levels, vec![0]);
    }

    /// 验证同级目录和链接不能重名。
    #[test]
    fn duplicate_sibling_names_are_rejected() {
        let mut config = ConnectionConfig::default();
        config.add_directory(None, "生产环境").unwrap();

        let error = config.add_directory(None, "生产环境").unwrap_err();

        assert_eq!(error, ConnectionValidationError::DuplicateName);
    }

    /// 验证编辑目录时仍会拦截同级重名。
    #[test]
    fn update_directory_rejects_duplicate_sibling_name() {
        let mut config = ConnectionConfig::default();
        let first = config.add_directory(None, "生产环境").unwrap();
        let second = config.add_directory(None, "测试环境").unwrap();

        let error = config.update_directory(second, "生产环境").unwrap_err();

        assert_eq!(error, ConnectionValidationError::DuplicateName);
        assert_eq!(config.directory(first).unwrap().name, "生产环境");
        assert_eq!(config.directory(second).unwrap().name, "测试环境");
    }

    /// 验证链接可以在任意目录与根层级之间移动，目标目录会自动展开。
    #[test]
    fn move_link_changes_parent_and_expands_target_directory() {
        let mut config = ConnectionConfig::default();
        let target = config.add_directory(None, "目标目录").unwrap();
        config.directory_mut(target).unwrap().expanded = false;
        let link_id = config
            .add_ssh_link(
                None,
                "app-01",
                SshLinkConfig {
                    host: "10.0.0.1".to_string(),
                    port: 22,
                    username: "deploy".to_string(),
                    credential_id: None,
                    password: "secret".to_string(),
                    private_key_path: None,
                    private_key_passphrase: None,
                },
            )
            .unwrap();

        assert!(config.move_link(link_id, Some(target)).unwrap());
        assert_eq!(config.link(link_id).unwrap().parent_id, Some(target));
        assert!(config.directory(target).unwrap().expanded);
        assert!(!config.move_link(link_id, Some(target)).unwrap());
        assert!(config.move_link(link_id, None).unwrap());
        assert_eq!(config.link(link_id).unwrap().parent_id, None);
    }

    /// 验证拖动链接不会覆盖目标目录中的同名目录或链接。
    #[test]
    fn move_link_rejects_duplicate_name_without_changing_parent() {
        let mut config = ConnectionConfig::default();
        let target = config.add_directory(None, "目标目录").unwrap();
        config.add_directory(Some(target), "app-01").unwrap();
        let link_id = config
            .add_ssh_link(
                None,
                "app-01",
                SshLinkConfig {
                    host: "10.0.0.1".to_string(),
                    port: 22,
                    username: "deploy".to_string(),
                    credential_id: None,
                    password: "secret".to_string(),
                    private_key_path: None,
                    private_key_passphrase: None,
                },
            )
            .unwrap();

        assert_eq!(
            config.move_link(link_id, Some(target)).unwrap_err(),
            ConnectionValidationError::DuplicateName
        );
        assert_eq!(config.link(link_id).unwrap().parent_id, None);
    }

    /// 验证非空目录不能删除，避免右键删除误删整棵子树。
    #[test]
    fn delete_directory_rejects_non_empty_directory() {
        let mut config = sample_config();
        let root = config
            .directories
            .iter()
            .find(|directory| directory.name == "生产环境")
            .unwrap()
            .id;

        let error = config.delete_node(root).unwrap_err();

        assert_eq!(error, ConnectionValidationError::DirectoryNotEmpty);
        assert!(config.directory(root).is_some());
    }

    /// 验证 SSH 链接可被删除，目录为空后也可以继续删除目录。
    #[test]
    fn delete_link_then_empty_directory_succeeds() {
        let mut config = sample_config();
        let link_id = config.links[0].id;
        let app_dir = config.links[0].parent_id.unwrap();

        assert_eq!(
            config.delete_node(link_id).unwrap(),
            ConnectionDeletedNodeKind::SshLink
        );
        assert!(config.link(link_id).is_none());
        assert_eq!(
            config.delete_node(app_dir).unwrap(),
            ConnectionDeletedNodeKind::Directory
        );
    }

    /// 验证 SSH 配置必须包含端口、主机、用户名和至少一种凭据。
    #[test]
    fn ssh_link_validation_rejects_missing_credentials() {
        let mut config = ConnectionConfig::default();

        let error = config
            .add_ssh_link(
                None,
                "app-01",
                SshLinkConfig {
                    host: "10.0.0.1".to_string(),
                    port: 22,
                    username: "deploy".to_string(),
                    credential_id: None,
                    password: String::new(),
                    private_key_path: None,
                    private_key_passphrase: None,
                },
            )
            .unwrap_err();

        assert_eq!(error, ConnectionValidationError::MissingCredential);
    }

    /// 验证 SSH 密码和私钥口令不会被裁剪，避免静默改写用户真实凭据。
    #[test]
    fn ssh_link_validation_preserves_secret_whitespace() {
        let ssh = SshLinkConfig {
            host: " 10.0.0.1 ".to_string(),
            port: 22,
            username: " deploy ".to_string(),
            credential_id: None,
            password: " secret ".to_string(),
            private_key_path: Some(" ~/.ssh/id_ed25519 ".to_string()),
            private_key_passphrase: Some(" phrase ".to_string()),
        }
        .normalized_for_save()
        .unwrap();

        assert_eq!(ssh.host, "10.0.0.1");
        assert_eq!(ssh.username, "deploy");
        assert_eq!(ssh.password, " secret ");
        assert_eq!(ssh.private_key_path.as_deref(), Some("~/.ssh/id_ed25519"));
        assert_eq!(ssh.private_key_passphrase.as_deref(), Some(" phrase "));
    }

    /// 验证 SMB 链接会生成 SMB 树行和地址提示。
    #[test]
    fn add_smb_link_creates_smb_tree_row() {
        let mut config = ConnectionConfig::default();
        let link_id = config
            .add_smb_link(
                None,
                "共享日志",
                SmbLinkConfig {
                    host: "10.0.0.2".to_string(),
                    port: 445,
                    share: "logs".to_string(),
                    initial_dir: "/runtime".to_string(),
                    domain: Some("WORKGROUP".to_string()),
                    username: "smbuser".to_string(),
                    credential_id: None,
                    password: "secret".to_string(),
                },
            )
            .unwrap();

        let rows = config.visible_rows("", Some(link_id));

        assert_eq!(rows[0].kind, ConnectionTreeRowKind::SmbLink);
        assert_eq!(
            rows[0].tooltip.as_deref(),
            Some("WORKGROUP\\smbuser@10.0.0.2:445/logs")
        );
    }

    /// 验证 RDP 链接会生成 RDP 树行、地址提示并保存为 RDP 协议。
    #[test]
    fn add_rdp_link_creates_rdp_tree_row() {
        let mut config = ConnectionConfig::default();
        let link_id = config
            .add_rdp_link(
                None,
                "生产桌面",
                RdpLinkConfig {
                    host: "10.0.0.3".to_string(),
                    port: DEFAULT_RDP_PORT,
                    username: "admin".to_string(),
                    domain: Some("WORKGROUP".to_string()),
                    password: "secret".to_string(),
                    credential_id: None,
                    desktop_width: None,
                    desktop_height: None,
                    trusted_certificate: None,
                },
            )
            .unwrap();

        let link = config.link(link_id).expect("应保存 RDP 链接");
        assert_eq!(link.protocol(), Some(ConnectionLinkKind::Rdp));
        assert_eq!(link.address_label(), "WORKGROUP\\admin@10.0.0.3:3389");
        let rows = config.visible_rows("", Some(link_id));
        assert_eq!(rows[0].kind, ConnectionTreeRowKind::RdpLink);
        assert_eq!(
            rows[0].tooltip.as_deref(),
            Some("WORKGROUP\\admin@10.0.0.3:3389")
        );
    }

    /// 验证 RDP 主机、用户名和桌面尺寸会在保存前校验并限制在安全范围内。
    #[test]
    fn rdp_link_validation_rejects_missing_fields_and_clamps_desktop() {
        let missing_host = RdpLinkConfig {
            host: " ".to_string(),
            port: DEFAULT_RDP_PORT,
            username: "admin".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(missing_host, ConnectionValidationError::MissingHost);

        let rdp = RdpLinkConfig {
            host: "10.0.0.3".to_string(),
            port: DEFAULT_RDP_PORT,
            username: "admin".to_string(),
            password: "secret".to_string(),
            desktop_width: Some(10),
            desktop_height: Some(10_000),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap();
        assert_eq!(rdp.desktop_width, Some(640));
        assert_eq!(rdp.desktop_height, Some(4320));
    }

    /// 验证 SMB 配置会拦截缺失密码，并规范化共享内初始目录。
    #[test]
    fn smb_link_validation_rejects_missing_password_and_normalizes_dir() {
        let error = SmbLinkConfig {
            host: "10.0.0.2".to_string(),
            port: 445,
            share: "logs".to_string(),
            initial_dir: "runtime".to_string(),
            domain: None,
            username: "smbuser".to_string(),
            credential_id: None,
            password: String::new(),
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(error, ConnectionValidationError::MissingPassword);

        let smb = SmbLinkConfig {
            host: "10.0.0.2".to_string(),
            port: 445,
            share: "logs".to_string(),
            initial_dir: "runtime/".to_string(),
            domain: None,
            username: "smbuser".to_string(),
            credential_id: None,
            password: "secret".to_string(),
        }
        .normalized_for_save()
        .unwrap();
        assert_eq!(smb.initial_dir, "/runtime");
    }

    /// 验证完整 UNC 地址能拆分为主机、共享名和共享内初始目录。
    #[test]
    fn parse_smb_unc_address_splits_host_share_and_dir() {
        let (host, share, initial_dir) = parse_smb_unc_address(
            r"\\192.168.7.173\ecology-customer2\Z\Z中国机械工业集团有限公司\历史文件\ecology",
        )
        .expect("完整 UNC 应能解析");
        assert_eq!(host, "192.168.7.173");
        assert_eq!(share, "ecology-customer2");
        assert_eq!(initial_dir, "/Z/Z中国机械工业集团有限公司/历史文件/ecology");
    }

    /// 验证正斜杠和 `smb://` 前缀的 UNC 地址同样能解析。
    #[test]
    fn parse_smb_unc_address_accepts_forward_slash_and_smb_prefix() {
        let (host, share, initial_dir) =
            parse_smb_unc_address("//host/share/a/b").expect("正斜杠 UNC 应能解析");
        assert_eq!(host, "host");
        assert_eq!(share, "share");
        assert_eq!(initial_dir, "/a/b");

        let (host, share, initial_dir) =
            parse_smb_unc_address("smb://HOST/share/a").expect("smb:// 前缀应能解析");
        assert_eq!(host, "HOST");
        assert_eq!(share, "share");
        assert_eq!(initial_dir, "/a");
    }

    /// 验证无路径的 UNC 地址初始目录归一化为根目录。
    #[test]
    fn parse_smb_unc_address_defaults_initial_dir_to_root() {
        let (host, share, initial_dir) =
            parse_smb_unc_address(r"\\host\share").expect("无路径 UNC 应能解析");
        assert_eq!(host, "host");
        assert_eq!(share, "share");
        assert_eq!(initial_dir, "/");
    }

    /// 验证非 UNC 形式和段数不足的输入返回 `None`，由调用方回退到分字段填写。
    #[test]
    fn parse_smb_unc_address_returns_none_for_plain_host_or_missing_share() {
        assert!(parse_smb_unc_address("192.168.7.173").is_none());
        assert!(parse_smb_unc_address(r"\\host").is_none());
        assert!(parse_smb_unc_address("").is_none());
    }

    /// 验证解析会先去除首尾空白，且连续分隔符不产生空段。
    #[test]
    fn parse_smb_unc_address_trims_and_skips_empty_segments() {
        let (host, share, initial_dir) =
            parse_smb_unc_address(r"  \\host\share\\dir  ").expect("含空白 UNC 应能解析");
        assert_eq!(host, "host");
        assert_eq!(share, "share");
        assert_eq!(initial_dir, "/dir");
    }

    /// 验证 Git HTTPS、标准 SSH 与 SCP 风格地址按各自凭据规则通过校验。
    #[test]
    fn git_link_validation_accepts_supported_urls_and_credentials() {
        let public_https = GitLinkConfig {
            url: "https://example.com/team/repo.git".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("公开 HTTPS Git 仓库应允许匿名读取");
        assert_eq!(public_https.url, "https://example.com/team/repo.git");

        let private_https = GitLinkConfig {
            url: "https://example.com/team/repo.git".to_string(),
            username: Some(" deploy ".to_string()),
            access_token: Some(" token with spaces ".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("HTTPS 用户名与令牌成对填写时应通过");
        assert_eq!(private_https.username.as_deref(), Some("deploy"));
        assert_eq!(
            private_https.access_token.as_deref(),
            Some(" token with spaces ")
        );

        for url in [
            "ssh://git@example.com:2222/team/repo.git",
            "git@example.com:team/repo.git",
        ] {
            GitLinkConfig {
                url: url.to_string(),
                private_key_path: Some(" ~/.ssh/id_ed25519 ".to_string()),
                ..Default::default()
            }
            .normalized_for_save()
            .expect("带内嵌用户名和私钥的 Git SSH 地址应通过");
        }
    }

    /// 验证 Git 拒绝不支持协议、URL 内嵌密码和不完整凭据组合。
    #[test]
    fn git_link_validation_rejects_unsafe_or_incomplete_credentials() {
        let unsupported = GitLinkConfig {
            url: "file:///tmp/repo.git".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(
            unsupported,
            ConnectionValidationError::UnsupportedRepositoryUrl
        );

        let embedded_password = GitLinkConfig {
            url: "https://user:secret@example.com/repo.git".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(
            embedded_password,
            ConnectionValidationError::EmbeddedUrlPassword
        );

        let missing_token = GitLinkConfig {
            url: "https://example.com/repo.git".to_string(),
            username: Some("deploy".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(
            missing_token,
            ConnectionValidationError::IncompleteHttpCredential
        );

        let missing_key = GitLinkConfig {
            url: "ssh://git@example.com/repo.git".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(missing_key, ConnectionValidationError::MissingPrivateKey);
    }

    /// 验证 SVN 接受 HTTP(S)/svn/svn+ssh，且支持匿名、密码和私钥三类明确配置。
    #[test]
    fn svn_link_validation_accepts_supported_read_only_transports() {
        SvnLinkConfig {
            url: "svn://example.com/repo".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("svn:// 应允许匿名读取");

        SvnLinkConfig {
            url: "svn://example.com/repo".to_string(),
            username: Some("reader".to_string()),
            credential_id: None,
            password: Some(" secret ".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("svn:// 用户名密码成对填写时应通过");

        SvnLinkConfig {
            url: "svn://reader@example.com/repo".to_string(),
            password: Some(" secret ".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("svn:// URL 内嵌用户名与表单密码配对时应通过");

        SvnLinkConfig {
            url: "http://10.1.3.12/svn/example/".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("HTTP SVN 应允许匿名读取");

        SvnLinkConfig {
            url: "https://reader@example.com/svn/repo".to_string(),
            password: Some(" secret ".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("HTTPS SVN 应支持用户名密码");

        SvnLinkConfig {
            url: "svn+ssh://svn@example.com/repo".to_string(),
            private_key_path: Some("~/.ssh/id_ed25519".to_string()),
            private_key_passphrase: Some(" phrase ".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .expect("svn+ssh:// 应支持显式私钥");
    }

    /// 验证 SVN 拒绝不支持的协议、内嵌密码、不完整密码和同时配置两种 SSH 身份。
    #[test]
    fn svn_link_validation_rejects_unsupported_or_ambiguous_credentials() {
        let file = SvnLinkConfig {
            url: "file:///srv/svn/repo".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(file, ConnectionValidationError::UnsupportedRepositoryUrl);

        let embedded_password = SvnLinkConfig {
            url: "svn://reader:secret@example.com/repo".to_string(),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(
            embedded_password,
            ConnectionValidationError::EmbeddedUrlPassword
        );

        let incomplete = SvnLinkConfig {
            url: "svn://example.com/repo".to_string(),
            username: Some("reader".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(
            incomplete,
            ConnectionValidationError::IncompletePasswordCredential
        );

        let conflicting = SvnLinkConfig {
            url: "svn+ssh://svn@example.com/repo".to_string(),
            password: Some("secret".to_string()),
            private_key_path: Some("~/.ssh/id_ed25519".to_string()),
            ..Default::default()
        }
        .normalized_for_save()
        .unwrap_err();
        assert_eq!(
            conflicting,
            ConnectionValidationError::ConflictingSshCredential
        );
    }

    /// 验证每个链接必须恰好配置一种协议，旧 SSH/SMB TOML 仍能反序列化。
    #[test]
    fn link_protocol_is_mutually_exclusive_and_legacy_toml_remains_compatible() {
        let legacy = r#"
            id = 7
            name = "legacy-ssh"

            [ssh]
            host = "example.com"
            port = 22
            username = "deploy"
            password = "secret"
        "#;
        let legacy_link: ConnectionLinkConfig =
            toml::from_str(legacy).expect("旧 SSH TOML 应继续兼容");
        assert_eq!(legacy_link.protocol(), Some(ConnectionLinkKind::Ssh));
        assert!(legacy_link.git.is_none());
        assert!(legacy_link.svn.is_none());

        let mut invalid = legacy_link;
        invalid.git = Some(GitLinkConfig {
            url: "https://example.com/repo.git".to_string(),
            ..Default::default()
        });
        assert_eq!(invalid.protocol(), None);
    }

    /// 验证仓库机密绝不进入序列化结果，且过滤与 Debug 输出都不会泄漏明文。
    ///
    /// 这是凭据改造的核心回归点：机密只能存在于系统凭据库（或本地密文表），
    /// 任何把这些字段重新写回设置文件的改动都会让本用例失败。
    #[test]
    fn repository_secrets_never_serialize_and_stay_redacted() {
        let mut config = ConnectionConfig::default();
        let link_id = config
            .add_git_link(
                None,
                "private-repo",
                GitLinkConfig {
                    url: "https://example.com/repo.git".to_string(),
                    username: Some("reader".to_string()),
                    access_token: Some("super-secret-token".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        let link = config.link(link_id).unwrap();
        let serialized = toml::to_string(link).expect("Git 链接应能序列化");

        assert!(
            !serialized.contains("super-secret-token"),
            "访问令牌不得进入设置文件：{serialized}"
        );
        assert!(!link.matches_query("super-secret-token"));
        assert!(!format!("{link:?}").contains("super-secret-token"));

        // SSH 私钥口令同样不得序列化；单独验证，避免与 HTTPS 凭据校验规则冲突。
        let ssh = SshLinkConfig {
            host: "example.com".to_string(),
            username: "deploy".to_string(),
            private_key_path: Some("/home/deploy/.ssh/id_ed25519".to_string()),
            private_key_passphrase: Some("super-secret-phrase".to_string()),
            ..Default::default()
        };
        let serialized = toml::to_string(&ssh).expect("SSH 链接应能序列化");
        assert!(
            !serialized.contains("super-secret-phrase"),
            "私钥口令不得进入设置文件：{serialized}"
        );
        assert!(!format!("{ssh:?}").contains("super-secret-phrase"));
    }

    /// 验证连接机密覆盖全部协议槽位，且槽位标识是稳定的持久化契约。
    #[test]
    fn secret_slots_cover_every_protocol_and_round_trip() {
        let mut link = ConnectionLinkConfig {
            id: 5,
            parent_id: None,
            name: "all-protocols".to_string(),
            ssh: Some(SshLinkConfig {
                password: "ssh-pass".to_string(),
                private_key_passphrase: Some("ssh-phrase".to_string()),
                ..Default::default()
            }),
            smb: None,
            git: None,
            svn: None,
            rdp: None,
        };

        let slots = link.secret_slots();
        assert_eq!(slots.len(), 2);
        assert_eq!(
            slots[0],
            (
                ConnectionSecretSlot::SshPassword,
                Some("ssh-pass".to_string())
            )
        );

        // 清除槽位后必须读回 `None`，而不是空字符串残留。
        assert!(link.set_secret_slot(ConnectionSecretSlot::SshPassword, None));
        link.set_secret_slot(
            ConnectionSecretSlot::SshKeyPassphrase,
            Some("new-phrase".to_string()),
        );
        let slots = link.secret_slots();
        assert_eq!(slots[0], (ConnectionSecretSlot::SshPassword, None));
        assert_eq!(
            slots[1],
            (
                ConnectionSecretSlot::SshKeyPassphrase,
                Some("new-phrase".to_string())
            )
        );

        // 协议不匹配的槽位必须被拒绝，避免把机密写到错误的链接上。
        assert!(!link.set_secret_slot(ConnectionSecretSlot::SmbPassword, Some("x".to_string())));
        assert_eq!(
            ConnectionSecretSlot::SvnKeyPassphrase.as_str(),
            "svn_key_passphrase"
        );
    }

    /// 共用凭据应统计引用连接，且绑定连接不再保存重复密码。
    #[test]
    fn shared_credential_counts_usage_and_skips_inline_password_slot() {
        let mut config = ConnectionConfig::default();
        let credential_id = config
            .create_credential(
                "运维账号",
                "deploy",
                None,
                vec![ConnectionLinkKind::Ssh, ConnectionLinkKind::Smb],
                false,
                "shared-secret",
            )
            .unwrap();
        let link_id = config
            .add_ssh_link(
                None,
                "app-01",
                SshLinkConfig {
                    host: "10.0.0.1".to_string(),
                    port: 22,
                    username: "deploy".to_string(),
                    credential_id: Some(credential_id),
                    password: String::new(),
                    private_key_path: None,
                    private_key_passphrase: None,
                },
            )
            .unwrap();

        assert_eq!(config.credential_usage_count(credential_id), 1);
        config.rehydrate_credential_passwords(None);
        let link = config.link(link_id).unwrap();
        assert_eq!(link.ssh.as_ref().unwrap().password, "shared-secret");
        assert!(
            link.secret_slots()
                .iter()
                .all(|(slot, _)| *slot != ConnectionSecretSlot::SshPassword),
            "绑定共用凭据后不得再持久化连接内联密码"
        );
        assert!(matches!(
            config.delete_credential(credential_id),
            Err(ConnectionValidationError::CredentialInUse(1))
        ));
    }

    /// 凭据不支持的协议不能绑定，更新密码后应同步到所有引用连接。
    #[test]
    fn shared_credential_rejects_protocol_mismatch_and_updates_bound_links() {
        let mut config = ConnectionConfig::default();
        let credential_id = config
            .create_credential(
                "SMB 账号",
                "smbuser",
                Some("WORKGROUP".to_string()),
                vec![ConnectionLinkKind::Smb],
                false,
                "old-secret",
            )
            .unwrap();
        let ssh = SshLinkConfig {
            host: "10.0.0.1".to_string(),
            port: 22,
            username: "deploy".to_string(),
            credential_id: Some(credential_id),
            password: String::new(),
            private_key_path: None,
            private_key_passphrase: None,
        };
        assert!(matches!(
            config.add_ssh_link(None, "app-01", ssh),
            Err(ConnectionValidationError::CredentialProtocolMismatch)
        ));

        let link_id = config
            .add_smb_link(
                None,
                "共享日志",
                SmbLinkConfig {
                    host: "10.0.0.2".to_string(),
                    port: 445,
                    share: "logs".to_string(),
                    initial_dir: "/".to_string(),
                    domain: Some("WORKGROUP".to_string()),
                    username: "smbuser".to_string(),
                    credential_id: Some(credential_id),
                    password: String::new(),
                },
            )
            .unwrap();
        assert!(matches!(
            config.update_credential(
                credential_id,
                "SMB 账号",
                "smbuser",
                Some("WORKGROUP".to_string()),
                vec![ConnectionLinkKind::Ssh],
                false,
                Some("new-secret"),
            ),
            Err(ConnectionValidationError::CredentialProtocolMismatch)
        ));
        config
            .update_credential(
                credential_id,
                "SMB 账号",
                "smbuser",
                Some("WORKGROUP".to_string()),
                vec![ConnectionLinkKind::Smb],
                false,
                Some("new-secret"),
            )
            .unwrap();
        config.rehydrate_credential_passwords(Some(credential_id));
        assert_eq!(
            config.link(link_id).unwrap().smb.as_ref().unwrap().password,
            "new-secret"
        );
    }

    /// 同一用户名只保留最后一个默认凭据，不同用户名互不影响。
    #[test]
    fn shared_credential_default_is_unique_per_username() {
        let mut config = ConnectionConfig::default();
        let first = config
            .create_credential(
                "旧默认",
                "ops",
                None,
                vec![ConnectionLinkKind::Ssh],
                true,
                "one",
            )
            .unwrap();
        let second = config
            .create_credential(
                "新默认",
                "ops",
                None,
                vec![ConnectionLinkKind::Ssh],
                true,
                "two",
            )
            .unwrap();
        let other_user = config
            .create_credential(
                "其他账号",
                "deploy",
                None,
                vec![ConnectionLinkKind::Smb],
                true,
                "three",
            )
            .unwrap();

        assert!(!config.credential(first).unwrap().is_default);
        assert!(config.credential(second).unwrap().is_default);
        assert!(config.credential(other_user).unwrap().is_default);
        assert_eq!(
            config
                .default_credential_for_new_link(ConnectionLinkKind::Ssh)
                .map(|credential| credential.id),
            Some(second)
        );
    }
}
