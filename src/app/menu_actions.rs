//! 文件职责：提取右键上下文菜单和下拉菜单的打开、条目构建与动作分发方法到独立子模块。

use super::*;
use crate::remote::connection::ConnectionLinkKind;
use crate::ui::components::icon::ArgusIcon;

impl ArgusApp {
    /// 在指定窗口坐标打开标签页右键菜单。
    pub(crate) fn open_tab_context_menu(&mut self, tab_id: usize, anchor: Point<Pixels>) {
        if !self.tabs.iter().any(|tab| tab.id == tab_id) {
            self.placeholder_notice = "未找到可操作的标签页".to_string();
            return;
        }

        self.tab_menu_scroll = UniformListScrollHandle::new();
        self.active_menu = Some(ActiveMenu {
            kind: ActiveMenuKind::TabContext { tab_id },
            anchor,
        });
    }

    /// 在指定窗口坐标打开全部标签页溢出菜单。
    pub(crate) fn open_tab_overflow_menu(&mut self, anchor: Point<Pixels>) {
        self.tab_menu_scroll = UniformListScrollHandle::new();
        self.active_menu = Some(ActiveMenu {
            kind: ActiveMenuKind::TabOverflow,
            anchor,
        });
    }

    /// 在搜索结果面板指定窗口坐标打开批量操作右键菜单。
    pub(crate) fn open_search_results_context_menu(&mut self, anchor: Point<Pixels>) {
        if self.log_search.result_groups.is_empty() {
            self.placeholder_notice = "暂无可操作的搜索结果分组".to_string();
            return;
        }

        self.tab_menu_scroll = UniformListScrollHandle::new();
        self.active_menu = Some(ActiveMenu {
            kind: ActiveMenuKind::SearchResultsPanel,
            anchor,
        });
    }

    /// 在来源树指定窗口坐标打开日志候选或 Runtime 目录节点右键菜单。
    pub(crate) fn open_source_tree_context_menu(
        &mut self,
        source_id: SourceId,
        anchor: Point<Pixels>,
    ) {
        let Some(source) = self.source_registry.node(source_id) else {
            self.placeholder_notice = "未找到可操作的来源节点".to_string();
            return;
        };
        // 普通文件即使不是分析候选也支持“另存为”，因此两种可用性取并集。
        if !self.source_supports_any_analysis_context_menu(source_id)
            && !self.source_is_exportable_file(source_id)
        {
            self.placeholder_notice = format!("{} 不是可分析的日志候选", source.label);
            return;
        }

        self.tab_menu_scroll = UniformListScrollHandle::new();
        self.active_menu = Some(ActiveMenu {
            kind: ActiveMenuKind::SourceTree { source_id },
            anchor,
        });
    }

    /// 在链接树指定窗口坐标打开目录或 SSH 链接右键菜单。
    pub(crate) fn open_connection_tree_context_menu(
        &mut self,
        node_id: ConnectionNodeId,
        anchor: Point<Pixels>,
    ) {
        if !self.config.connections.is_directory(node_id)
            && !self.config.connections.is_link(node_id)
        {
            self.placeholder_notice = "未找到可操作的连接节点".to_string();
            return;
        }

        self.selected_connection_node_id = Some(node_id);
        self.tab_menu_scroll = UniformListScrollHandle::new();
        self.active_menu = Some(ActiveMenu {
            kind: ActiveMenuKind::ConnectionTree { node_id },
            anchor,
        });
    }

    /// 在链接树空白处打开新建链接菜单；新建链接固定归属根目录。
    pub(crate) fn open_connection_blank_context_menu(&mut self, anchor: Point<Pixels>) {
        self.selected_connection_node_id = None;
        self.open_connection_link_create_menu(anchor);
    }

    /// 在指定窗口坐标打开新增链接类型下拉菜单。
    pub(crate) fn open_connection_link_create_menu(&mut self, anchor: Point<Pixels>) {
        self.tab_menu_scroll = UniformListScrollHandle::new();
        self.active_menu = Some(ActiveMenu {
            kind: ActiveMenuKind::ConnectionLinkCreate,
            anchor,
        });
    }

    /// 关闭当前活动菜单。
    pub(crate) fn close_active_menu(&mut self) {
        self.active_menu = None;
    }

    /// 返回当前活动菜单应展示的菜单项。
    pub(crate) fn active_menu_entries(&self) -> Vec<MenuEntry> {
        let Some(active_menu) = &self.active_menu else {
            return Vec::new();
        };

        match active_menu.kind {
            ActiveMenuKind::TabContext { tab_id } => vec![
                MenuEntry::new("关闭当前", MenuAction::CloseTab { tab_id }),
                MenuEntry::new("关闭其他", MenuAction::CloseOtherTabs { tab_id }),
                MenuEntry::new("关闭全部", MenuAction::CloseAllTabs).danger(),
            ],
            ActiveMenuKind::TabOverflow => self
                .tabs
                .iter()
                .map(|tab| {
                    MenuEntry::new(
                        tab.title.clone(),
                        MenuAction::ActivateTab { tab_id: tab.id },
                    )
                    .selected(Some(tab.id) == self.active_tab_id)
                    // 行尾关闭按钮：不切换标签，直接关闭对应标签。
                    .with_trailing_action(MenuAction::CloseTab { tab_id: tab.id })
                })
                .collect(),
            ActiveMenuKind::SearchResultsPanel => vec![
                MenuEntry::new("全部展开", MenuAction::ExpandAllSearchResults),
                MenuEntry::new("全部收起", MenuAction::CollapseAllSearchResults),
            ],
            ActiveMenuKind::SourceTree { source_id } => {
                let mut entries = Vec::new();
                if self.source_supports_jstack_analysis(source_id) {
                    entries.push(
                        MenuEntry::new(
                            "Jstack线程日志分析",
                            MenuAction::OpenJstackAnalysis { source_id },
                        )
                        .with_icon(ArgusIcon::Activity),
                    );
                }
                if self.source_supports_runtime_analysis(source_id) {
                    entries.push(
                        MenuEntry::new(
                            "Runtime日志解析",
                            MenuAction::OpenRuntimeAnalysis { source_id },
                        )
                        .with_icon(ArgusIcon::Timer),
                    );
                }
                let assistant_tabs = self
                    .tabs
                    .iter()
                    .filter(|tab| matches!(tab.kind, TabKind::Assistant { .. }))
                    .collect::<Vec<_>>();
                let assistant_action = if assistant_tabs.len() > 1 {
                    MenuAction::OpenAssistantPicker { source_id }
                } else {
                    MenuAction::AddSourceToAssistant {
                        source_id,
                        session_id: assistant_tabs.first().map(|tab| tab.id),
                    }
                };
                let has_assistant_picker =
                    matches!(assistant_action, MenuAction::OpenAssistantPicker { .. });
                let mut add_entry = MenuEntry::new("添加到智能助手", assistant_action)
                    .with_icon(ArgusIcon::SmartAnalysis);
                if has_assistant_picker {
                    add_entry = add_entry.with_submenu();
                }
                entries.push(add_entry);
                // 另存为放在菜单最后，避免分析类入口被文件操作打断。
                if self.source_is_exportable_file(source_id) {
                    entries.push(
                        MenuEntry::new("另存为", MenuAction::SaveSourceAs { source_id })
                            .with_icon(ArgusIcon::FileDown),
                    );
                }
                entries
            }
            ActiveMenuKind::SourceTreeAssistantPicker { source_id } => self
                .tabs
                .iter()
                .filter(|tab| matches!(tab.kind, TabKind::Assistant { .. }))
                .map(|tab| {
                    MenuEntry::new(
                        tab.title.clone(),
                        MenuAction::AddSourceToAssistant {
                            source_id,
                            session_id: Some(tab.id),
                        },
                    )
                    .with_icon(ArgusIcon::SmartAnalysis)
                })
                .collect(),
            ActiveMenuKind::ConnectionTree { node_id } => {
                if self.config.connections.is_directory(node_id) {
                    // 目录菜单直接提供四种协议的新建入口；父目录由右键选中的节点推导。
                    vec![
                        MenuEntry::new("新建 SSH 链接", MenuAction::NewSshConnectionLink)
                            .with_icon(ArgusIcon::Terminal),
                        MenuEntry::new("新建 SMB 链接", MenuAction::NewSmbConnectionLink)
                            .with_icon(ArgusIcon::Database),
                        MenuEntry::new("新建 Git 链接", MenuAction::NewGitConnectionLink)
                            .with_icon(ArgusIcon::GitBranch),
                        MenuEntry::new("新建 SVN 链接", MenuAction::NewSvnConnectionLink)
                            .with_icon(ArgusIcon::History),
                        MenuEntry::new("新建 RDP 链接", MenuAction::NewRdpConnectionLink)
                            .with_icon(ArgusIcon::Desktop),
                        MenuEntry::new("编辑目录", MenuAction::EditConnectionNode { node_id })
                            .with_icon(ArgusIcon::Rename),
                        MenuEntry::new("删除目录", MenuAction::DeleteConnectionNode { node_id })
                            .danger()
                            .with_icon(ArgusIcon::Trash),
                    ]
                } else {
                    // 与树渲染同一口径：无协议信息的旧配置按 SSH 处理。
                    let is_ssh_link = self.config.connections.link(node_id).is_some_and(|link| {
                        matches!(link.protocol(), Some(ConnectionLinkKind::Ssh) | None)
                    });
                    let mut entries = Vec::new();
                    if is_ssh_link {
                        entries.push(
                            MenuEntry::new(
                                "文件管理",
                                MenuAction::OpenSftpFileManagerFromLink { link_id: node_id },
                            )
                            .with_icon(ArgusIcon::FolderOpen),
                        );
                    }
                    entries.push(
                        MenuEntry::new("编辑链接", MenuAction::EditConnectionNode { node_id })
                            .with_icon(ArgusIcon::Rename),
                    );
                    entries.push(
                        MenuEntry::new("删除链接", MenuAction::DeleteConnectionNode { node_id })
                            .danger()
                            .with_icon(ArgusIcon::Trash),
                    );
                    entries
                }
            }
            ActiveMenuKind::ConnectionLinkCreate => vec![
                MenuEntry::new("新建 SSH 链接", MenuAction::NewSshConnectionLink)
                    .with_icon(ArgusIcon::Terminal),
                MenuEntry::new("新建 SMB 链接", MenuAction::NewSmbConnectionLink)
                    .with_icon(ArgusIcon::Database),
                MenuEntry::new("新建 Git 链接", MenuAction::NewGitConnectionLink)
                    .with_icon(ArgusIcon::GitBranch),
                MenuEntry::new("新建 SVN 链接", MenuAction::NewSvnConnectionLink)
                    .with_icon(ArgusIcon::History),
                MenuEntry::new("新建 RDP 链接", MenuAction::NewRdpConnectionLink)
                    .with_icon(ArgusIcon::Desktop),
            ],
            ActiveMenuKind::TerminalContext { session_id } => {
                let mut entries = Vec::new();
                if self.can_copy_terminal_selection(session_id) {
                    entries.push(MenuEntry::new(
                        "复制",
                        MenuAction::CopyTerminalSelection { session_id },
                    ));
                }
                entries.push(MenuEntry::new(
                    "粘贴",
                    MenuAction::PasteTerminalClipboard { session_id },
                ));
                entries.push(MenuEntry::new(
                    "文件管理",
                    MenuAction::OpenSftpFileManager {
                        terminal_session_id: session_id,
                    },
                ));
                entries
            }
            ActiveMenuKind::RemoteFileEntry { session_id } => {
                let mut entries = Vec::new();
                if self.can_preview_remote_file_selection(session_id) {
                    entries.push(
                        MenuEntry::new(
                            "预览",
                            MenuAction::PreviewRemoteFileSelection { session_id },
                        )
                        .with_icon(ArgusIcon::FileText),
                    );
                }
                if self.can_compare_repository_file_selection(session_id) {
                    entries.push(
                        MenuEntry::new(
                            "对比",
                            MenuAction::CompareRepositoryFileSelection { session_id },
                        )
                        .with_icon(ArgusIcon::History),
                    );
                }
                if self.can_download_remote_file_selection(session_id) {
                    entries.push(
                        MenuEntry::new(
                            "下载",
                            MenuAction::DownloadRemoteFileSelection { session_id },
                        )
                        .with_icon(ArgusIcon::Download),
                    );
                }
                if self.can_rename_remote_file_selection(session_id) {
                    entries.push(
                        MenuEntry::new(
                            "重命名",
                            MenuAction::RenameRemoteFileSelection { session_id },
                        )
                        .with_icon(ArgusIcon::Rename),
                    );
                }
                if self.can_delete_remote_file_selection(session_id) {
                    entries.push(
                        MenuEntry::new("删除", MenuAction::DeleteRemoteFileSelection { session_id })
                            .with_icon(ArgusIcon::Trash)
                            .danger(),
                    );
                }
                entries
            }
            ActiveMenuKind::RepositoryVersions { session_id } => self
                .remote_file_sessions
                .get(&session_id)
                .map(|session| {
                    session
                        .repository_versions
                        .iter()
                        .map(|version| {
                            let prefix = match version.kind {
                                crate::remote::remote_file::RepositoryVersionKind::GitBranch => "分支 · ",
                                crate::remote::remote_file::RepositoryVersionKind::GitTag => "标签 · ",
                                crate::remote::remote_file::RepositoryVersionKind::SvnHead
                                | crate::remote::remote_file::RepositoryVersionKind::SvnRevision => "",
                            };
                            MenuEntry::new(
                                format!("{prefix}{}", version.label),
                                MenuAction::SwitchRepositoryVersion {
                                    session_id,
                                    version_id: version.id.clone(),
                                },
                            )
                            .selected(
                                session.selected_repository_version.as_deref()
                                    == Some(version.id.as_str()),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// 执行通用菜单动作，并在动作完成后关闭菜单。
    pub(crate) fn handle_menu_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::ActivateTab { tab_id } => self.activate_tab(tab_id),
            MenuAction::CloseTab { tab_id } => self.close_tab(tab_id),
            MenuAction::CloseOtherTabs { tab_id } => self.close_other_tabs(tab_id),
            MenuAction::CloseAllTabs => self.close_all_tabs(),
            MenuAction::ExpandAllSearchResults => self.expand_all_search_result_groups(),
            MenuAction::CollapseAllSearchResults => self.collapse_all_search_result_groups(),
            MenuAction::SaveSourceAs { .. } => {
                self.placeholder_notice = "另存为需要从来源树右键菜单触发".to_string();
            }
            MenuAction::OpenJstackAnalysis { .. } => {
                self.placeholder_notice = "Jstack 分析需要从界面菜单触发".to_string();
            }
            MenuAction::OpenRuntimeAnalysis { .. } => {
                self.placeholder_notice = "Runtime 分析需要从界面菜单触发".to_string();
            }
            MenuAction::AddSourceToAssistant { .. } | MenuAction::OpenAssistantPicker { .. } => {
                self.placeholder_notice = "添加到智能助手需要从来源树右键菜单触发".to_string();
            }
            MenuAction::EditConnectionNode { .. } => {
                self.placeholder_notice = "连接编辑需要从界面菜单触发".to_string();
            }
            MenuAction::DeleteConnectionNode { node_id } => {
                self.request_delete_connection_node(node_id);
            }
            MenuAction::NewSshConnectionLink
            | MenuAction::NewSmbConnectionLink
            | MenuAction::NewGitConnectionLink
            | MenuAction::NewSvnConnectionLink
            | MenuAction::NewRdpConnectionLink => {
                self.placeholder_notice = "新增链接需要从界面菜单触发".to_string();
            }
            MenuAction::OpenSftpFileManager { .. } => {
                self.placeholder_notice = "文件管理需要从界面菜单触发".to_string();
            }
            MenuAction::CopyTerminalSelection { .. } => {
                self.placeholder_notice = "复制需要从界面菜单触发".to_string();
            }
            MenuAction::PasteTerminalClipboard { .. } => {
                self.placeholder_notice = "粘贴需要从界面菜单触发".to_string();
            }
            MenuAction::OpenSftpFileManagerFromLink { .. } => {
                self.placeholder_notice = "文件管理需要从界面菜单触发".to_string();
            }
            MenuAction::DownloadRemoteFileSelection { .. } => {
                self.placeholder_notice = "文件下载需要从界面菜单触发".to_string();
            }
            MenuAction::PreviewRemoteFileSelection { .. } => {
                self.placeholder_notice = "文件预览需要从界面菜单触发".to_string();
            }
            MenuAction::CompareRepositoryFileSelection { .. } => {
                self.placeholder_notice = "版本对比需要从界面菜单触发".to_string();
            }
            MenuAction::RenameRemoteFileSelection { session_id } => {
                self.open_remote_file_rename_dialog(session_id);
            }
            MenuAction::DeleteRemoteFileSelection { session_id } => {
                self.request_delete_remote_file_entry(session_id);
            }
            MenuAction::SwitchRepositoryVersion {
                session_id,
                version_id,
            } => self.switch_repository_version(session_id, version_id),
        }

        self.close_active_menu();
    }

    /// 执行菜单行尾快捷操作。
    ///
    /// 与主操作的区别：标签下拉菜单的行尾关闭按钮只关闭对应标签，并保留下拉菜单，
    /// 便于连续关闭多个标签。
    pub(crate) fn handle_menu_trailing_action_with_context(
        &mut self,
        action: MenuAction,
        window: Option<&mut gpui::Window>,
        cx: &mut Context<Self>,
    ) {
        match action {
            MenuAction::CloseTab { tab_id } => {
                // `close_tab` 内部会收起当前菜单；这里恢复标签下拉菜单。
                let tab_overflow_menu = self
                    .active_menu
                    .clone()
                    .filter(|menu| matches!(menu.kind, ActiveMenuKind::TabOverflow));
                self.close_tab_with_context(tab_id, cx);
                // 关闭最后一个标签后不再恢复空的标签下拉菜单。
                self.active_menu = tab_overflow_menu.filter(|_| !self.tabs.is_empty());
            }
            other => self.handle_menu_action_with_context(other, window, cx),
        }
    }

    /// 执行需要 GPUI 上下文的菜单动作；普通动作复用无上下文分发。
    pub(crate) fn handle_menu_action_with_context(
        &mut self,
        action: MenuAction,
        window: Option<&mut gpui::Window>,
        cx: &mut Context<Self>,
    ) {
        match action {
            MenuAction::ActivateTab { tab_id } => {
                self.activate_tab_with_context(tab_id, cx);
                self.close_active_menu();
            }
            MenuAction::CloseTab { tab_id } => {
                self.close_tab_with_context(tab_id, cx);
                self.close_active_menu();
            }
            MenuAction::CloseOtherTabs { tab_id } => {
                self.close_other_tabs_with_context(tab_id, cx);
                self.close_active_menu();
            }
            MenuAction::CloseAllTabs => {
                self.close_all_tabs_with_context(cx);
                self.close_active_menu();
            }
            MenuAction::SaveSourceAs { source_id } => {
                self.save_source_as(source_id, cx);
                self.close_active_menu();
            }
            MenuAction::OpenJstackAnalysis { source_id } => {
                self.open_jstack_analysis_tab(source_id, cx);
                self.close_active_menu();
            }
            MenuAction::OpenRuntimeAnalysis { source_id } => {
                self.open_runtime_analysis_tab(source_id, cx);
                self.close_active_menu();
            }
            MenuAction::OpenAssistantPicker { source_id } => {
                self.open_assistant_picker_menu(source_id);
            }
            MenuAction::AddSourceToAssistant {
                source_id,
                session_id,
            } => {
                self.add_source_to_assistant(source_id, session_id, window, cx);
                self.close_active_menu();
            }
            MenuAction::EditConnectionNode { node_id } => {
                self.open_edit_connection_node_window(node_id, cx);
                self.close_active_menu();
            }
            MenuAction::DeleteConnectionNode { node_id } => {
                self.request_delete_connection_node(node_id);
                self.close_active_menu();
            }
            MenuAction::NewSshConnectionLink => {
                self.open_new_ssh_link_dialog(cx);
                self.close_active_menu();
            }
            MenuAction::NewSmbConnectionLink => {
                self.open_new_smb_link_dialog(cx);
                self.close_active_menu();
            }
            MenuAction::NewGitConnectionLink => {
                self.open_new_git_link_dialog(cx);
                self.close_active_menu();
            }
            MenuAction::NewSvnConnectionLink => {
                self.open_new_svn_link_dialog(cx);
                self.close_active_menu();
            }
            MenuAction::NewRdpConnectionLink => {
                self.open_new_rdp_link_dialog(cx);
                self.close_active_menu();
            }
            MenuAction::OpenSftpFileManager {
                terminal_session_id,
            } => {
                self.open_sftp_file_manager_from_terminal(terminal_session_id, cx);
                self.close_active_menu();
            }
            MenuAction::CopyTerminalSelection { session_id } => {
                self.copy_terminal_selection(session_id, cx);
                self.close_active_menu();
            }
            MenuAction::PasteTerminalClipboard { session_id } => {
                self.paste_terminal_clipboard(session_id, cx);
                self.close_active_menu();
            }
            MenuAction::OpenSftpFileManagerFromLink { link_id } => {
                self.open_sftp_file_manager_from_link(link_id, cx);
                self.close_active_menu();
            }
            MenuAction::DownloadRemoteFileSelection { session_id } => {
                self.choose_remote_file_download_target(session_id, cx);
                self.close_active_menu();
            }
            MenuAction::PreviewRemoteFileSelection { session_id } => {
                self.preview_remote_file_selection(session_id, cx);
                self.close_active_menu();
            }
            MenuAction::CompareRepositoryFileSelection { session_id } => {
                self.open_repository_file_diff_dialog(session_id);
                self.close_active_menu();
            }
            MenuAction::RenameRemoteFileSelection { session_id } => {
                self.open_remote_file_rename_dialog(session_id);
                self.close_active_menu();
            }
            MenuAction::DeleteRemoteFileSelection { session_id } => {
                self.request_delete_remote_file_entry(session_id);
                self.close_active_menu();
            }
            MenuAction::SwitchRepositoryVersion {
                session_id,
                version_id,
            } => {
                self.switch_repository_version(session_id, version_id);
                self.close_active_menu();
            }
            other => self.handle_menu_action(other),
        }
    }
}
