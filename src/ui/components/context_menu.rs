//! 文件职责：提供通用上下文菜单与下拉菜单组件。
//! 创建日期：2026-06-09
//! 修改日期：2026-10-29
//! 作者：Argus 开发团队
//! 主要功能：按窗口坐标渲染可滚动菜单，并将菜单项动作分发给应用状态。

use std::ops::Range;

use crate::app::ArgusApp;
use crate::loader::SourceId;
use crate::remote::connection::ConnectionNodeId;
use crate::theme::AppTheme;
use crate::ui::components::icon::{ArgusIcon, render_icon};
use crate::ui::components::icon_button::{IconButtonSize, render_icon_button};
use gpui::{
    Context, Corner, IntoElement, Pixels, Point, SharedString, UniformListScrollHandle, anchored,
    div, prelude::*, px, rgb, rgba, uniform_list,
};

/// 标签页右键菜单宽度，紧贴三项动作文本但保留舒适内边距。
const TAB_CONTEXT_MENU_WIDTH: f32 = 132.0;
/// 标签页溢出菜单宽度，保留长日志文件名的展示空间。
const TAB_OVERFLOW_MENU_WIDTH: f32 = 220.0;
/// 搜索结果面板菜单宽度，仅包含展开/收起两项批量动作。
const SEARCH_RESULTS_MENU_WIDTH: f32 = 132.0;
/// 来源树右键菜单宽度，容纳 Jstack 和 Runtime 分析中文动作。
pub(crate) const SOURCE_TREE_CONTEXT_MENU_WIDTH: f32 = 188.0;
/// 智能助手选择二级菜单宽度，容纳带序号的页签名称。
pub(crate) const SOURCE_ASSISTANT_PICKER_MENU_WIDTH: f32 = 168.0;
/// 链接树右键菜单宽度，容纳编辑和删除动作。
const CONNECTION_TREE_CONTEXT_MENU_WIDTH: f32 = 152.0;
/// 新增链接类型下拉菜单宽度，容纳 SSH/SMB/Git/SVN 四种连接类型。
const CONNECTION_LINK_CREATE_MENU_WIDTH: f32 = 168.0;
/// 终端右键菜单宽度，容纳文件管理动作。
const TERMINAL_CONTEXT_MENU_WIDTH: f32 = 132.0;
/// 远程文件行右键菜单宽度，容纳下载、重命名和删除动作。
const REMOTE_FILE_ENTRY_CONTEXT_MENU_WIDTH: f32 = 132.0;
/// Git 版本下拉菜单宽度，兼顾较长分支和标签名。
const REPOSITORY_VERSION_MENU_WIDTH: f32 = 260.0;
/// 菜单项固定行高，供 `uniform_list` 稳定计算滚动范围。
pub(crate) const MENU_ROW_HEIGHT: f32 = 34.0;
/// 菜单项水平内边距，和标签页右键菜单保持一致的舒展感。
const MENU_ENTRY_HORIZONTAL_PADDING: f32 = 12.0;
/// 菜单最大高度，超出后只在菜单内部滚动。
const MENU_MAX_HEIGHT: f32 = 280.0;
/// 菜单贴边保护距离，避免浮层紧贴窗口边缘。
const MENU_WINDOW_MARGIN: f32 = 8.0;

/// 当前打开的菜单类型。
#[derive(Clone, Debug)]
pub(crate) enum ActiveMenuKind {
    /// 标签页右键菜单，动作作用于指定标签。
    TabContext {
        /// 被右键点击的标签 ID。
        tab_id: usize,
    },
    /// 标签溢出下拉菜单，展示全部标签并支持切换。
    TabOverflow,
    /// 搜索结果面板右键菜单，动作作用于全部结果分组。
    SearchResultsPanel,
    /// 来源树右键菜单，动作作用于被点击的日志候选节点或当前多选集合。
    SourceTree {
        /// 被右键点击的来源节点 ID。
        source_id: SourceId,
    },
    /// 来源树“添加到智能助手”的二级菜单。
    SourceTreeAssistantPicker {
        /// 被右键点击的来源节点 ID。
        source_id: SourceId,
    },
    /// 链接树右键菜单，动作作用于被点击的目录或 SSH 链接。
    ConnectionTree {
        /// 被右键点击的连接节点 ID。
        node_id: ConnectionNodeId,
    },
    /// 新增链接类型下拉菜单，动作作用于当前链接树选中目录上下文。
    ConnectionLinkCreate,
    /// 终端右键菜单，动作作用于指定 SSH 终端会话。
    TerminalContext {
        /// 被右键点击的终端会话 ID。
        session_id: usize,
    },
    /// 远程文件管理表格行右键菜单，动作作用于当前选中的远程条目。
    RemoteFileEntry {
        /// 被右键点击的远程文件会话 ID。
        session_id: usize,
    },
    /// Git 分支/标签版本下拉菜单。
    RepositoryVersions {
        /// 仓库文件管理会话 ID。
        session_id: usize,
    },
}

/// 当前打开的菜单状态。
#[derive(Clone, Debug)]
pub(crate) struct ActiveMenu {
    /// 菜单类型，用于决定菜单项集合。
    pub kind: ActiveMenuKind,
    /// 菜单锚点，使用窗口坐标以便跨布局区域定位。
    pub anchor: Point<Pixels>,
}

/// 菜单项点击后要执行的应用动作。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MenuAction {
    /// 激活指定标签页。
    ActivateTab {
        /// 目标标签 ID。
        tab_id: usize,
    },
    /// 关闭指定标签页。
    CloseTab {
        /// 目标标签 ID。
        tab_id: usize,
    },
    /// 关闭指定标签之外的所有标签。
    CloseOtherTabs {
        /// 需要保留的标签 ID。
        tab_id: usize,
    },
    /// 关闭全部标签，并保留一个空标签。
    CloseAllTabs,
    /// 展开全部搜索结果文件分组。
    ExpandAllSearchResults,
    /// 收起全部搜索结果文件分组。
    CollapseAllSearchResults,
    /// 把选中的来源文件另存到用户指定的目标目录。
    SaveSourceAs {
        /// 右键触发另存的来源节点 ID。
        source_id: SourceId,
    },
    /// 打开 Jstack 线程日志分析页签。
    OpenJstackAnalysis {
        /// 右键触发分析的来源节点 ID。
        source_id: SourceId,
    },
    /// 打开 Runtime 请求日志分析页签。
    OpenRuntimeAnalysis {
        /// 右键触发分析的来源节点 ID。
        source_id: SourceId,
    },
    /// 把来源节点作为“@”引用添加到指定智能助手；`None` 表示新建助手。
    AddSourceToAssistant {
        /// 右键触发的来源节点 ID。
        source_id: SourceId,
        /// 目标助手页签 ID；为空时新建。
        session_id: Option<usize>,
    },
    /// 打开智能助手选择二级菜单。
    OpenAssistantPicker {
        /// 右键触发的来源节点 ID。
        source_id: SourceId,
    },
    /// 编辑链接目录或 SSH 链接。
    EditConnectionNode {
        /// 右键触发编辑的连接节点 ID。
        node_id: ConnectionNodeId,
    },
    /// 删除链接目录或 SSH 链接。
    DeleteConnectionNode {
        /// 右键触发删除的连接节点 ID。
        node_id: ConnectionNodeId,
    },
    /// 打开新增 SSH 链接窗口。
    NewSshConnectionLink,
    /// 打开新增 SMB 链接窗口。
    NewSmbConnectionLink,
    /// 打开新增 Git 链接窗口。
    NewGitConnectionLink,
    /// 打开新增 SVN 链接窗口。
    NewSvnConnectionLink,
    /// 打开新增 RDP 远程桌面链接窗口。
    NewRdpConnectionLink,
    /// 从 SSH 终端打开 SFTP 文件管理标签页。
    OpenSftpFileManager {
        /// 终端会话 ID。
        terminal_session_id: usize,
    },
    /// 复制指定 SSH 终端的当前选区。
    CopyTerminalSelection {
        /// 终端会话 ID。
        session_id: usize,
    },
    /// 向指定 SSH 终端粘贴剪贴板文本。
    PasteTerminalClipboard {
        /// 终端会话 ID。
        session_id: usize,
    },
    /// 从 SSH 链接树节点直接打开 SFTP 文件管理标签页。
    OpenSftpFileManagerFromLink {
        /// 目标 SSH 链接节点 ID。
        link_id: ConnectionNodeId,
    },
    /// 下载远程文件管理中当前选中的普通文件。
    DownloadRemoteFileSelection {
        /// 远程文件会话 ID。
        session_id: usize,
    },
    /// 预览远程文件管理中当前选中的普通文件。
    PreviewRemoteFileSelection {
        /// 远程文件会话 ID。
        session_id: usize,
    },
    /// 对比 SVN 文件当前版本与指定修订。
    CompareRepositoryFileSelection {
        /// 远程文件会话 ID。
        session_id: usize,
    },
    /// 重命名远程文件管理中当前选中的文件或目录。
    RenameRemoteFileSelection {
        /// 远程文件会话 ID。
        session_id: usize,
    },
    /// 删除远程文件管理中当前选中的普通文件或空目录。
    DeleteRemoteFileSelection {
        /// 远程文件会话 ID。
        session_id: usize,
    },
    /// 切换仓库文件管理会话的 Git 分支或标签。
    SwitchRepositoryVersion {
        /// 仓库文件管理会话 ID。
        session_id: usize,
        /// 后端识别的完整引用 ID。
        version_id: String,
    },
}

impl MenuAction {
    /// 返回菜单项元素 ID 使用的稳定后缀。
    fn id_suffix(&self) -> String {
        match self {
            Self::ActivateTab { tab_id } => format!("activate-tab-{tab_id}"),
            Self::CloseTab { tab_id } => format!("close-tab-{tab_id}"),
            Self::CloseOtherTabs { tab_id } => format!("close-other-tabs-{tab_id}"),
            Self::CloseAllTabs => "close-all-tabs".to_string(),
            Self::ExpandAllSearchResults => "expand-all-search-results".to_string(),
            Self::CollapseAllSearchResults => "collapse-all-search-results".to_string(),
            Self::SaveSourceAs { source_id } => format!("save-source-as-{source_id}"),
            Self::OpenJstackAnalysis { source_id } => {
                format!("open-jstack-analysis-{source_id}")
            }
            Self::OpenRuntimeAnalysis { source_id } => {
                format!("open-runtime-analysis-{source_id}")
            }
            Self::AddSourceToAssistant {
                source_id,
                session_id,
            } => format!(
                "add-source-to-assistant-{source_id}-{}",
                session_id.map_or_else(|| "new".to_string(), |id| id.to_string())
            ),
            Self::OpenAssistantPicker { source_id } => {
                format!("open-assistant-picker-{source_id}")
            }
            Self::EditConnectionNode { node_id } => format!("edit-connection-node-{node_id}"),
            Self::DeleteConnectionNode { node_id } => {
                format!("delete-connection-node-{node_id}")
            }
            Self::NewSshConnectionLink => "new-ssh-connection-link".to_string(),
            Self::NewSmbConnectionLink => "new-smb-connection-link".to_string(),
            Self::NewGitConnectionLink => "new-git-connection-link".to_string(),
            Self::NewSvnConnectionLink => "new-svn-connection-link".to_string(),
            Self::NewRdpConnectionLink => "new-rdp-connection-link".to_string(),
            Self::OpenSftpFileManager {
                terminal_session_id,
            } => format!("open-remote-file-manager-{terminal_session_id}"),
            Self::CopyTerminalSelection { session_id } => {
                format!("copy-terminal-selection-{session_id}")
            }
            Self::PasteTerminalClipboard { session_id } => {
                format!("paste-terminal-clipboard-{session_id}")
            }
            Self::OpenSftpFileManagerFromLink { link_id } => {
                format!("open-remote-file-manager-from-link-{link_id}")
            }
            Self::DownloadRemoteFileSelection { session_id } => {
                format!("download-remote-file-selection-{session_id}")
            }
            Self::PreviewRemoteFileSelection { session_id } => {
                format!("preview-remote-file-selection-{session_id}")
            }
            Self::CompareRepositoryFileSelection { session_id } => {
                format!("compare-svn-file-selection-{session_id}")
            }
            Self::RenameRemoteFileSelection { session_id } => {
                format!("rename-remote-file-selection-{session_id}")
            }
            Self::DeleteRemoteFileSelection { session_id } => {
                format!("delete-remote-file-selection-{session_id}")
            }
            Self::SwitchRepositoryVersion {
                session_id,
                version_id,
            } => format!(
                "switch-repository-version-{session_id}-{}",
                version_id.replace(['/', ':'], "-")
            ),
        }
    }
}

/// 菜单渲染条目。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MenuEntry {
    /// 展示文案。
    pub label: String,
    /// 点击动作。
    pub action: MenuAction,
    /// 是否为当前选中项。
    pub is_selected: bool,
    /// 是否为破坏性操作，用于后续可选的颜色强调。
    pub is_danger: bool,
    /// 行尾快捷操作；有值时在条目右侧渲染关闭图标按钮（标签下拉菜单用）。
    pub trailing_action: Option<MenuAction>,
    /// 菜单项图标；`None` 时只显示文字。
    pub icon: Option<ArgusIcon>,
    /// 是否展开二级菜单；为 true 时在行尾展示向右箭头。
    pub has_submenu: bool,
}

impl MenuEntry {
    /// 创建普通菜单项。
    pub(crate) fn new(label: impl Into<String>, action: MenuAction) -> Self {
        Self {
            label: label.into(),
            action,
            is_selected: false,
            is_danger: false,
            trailing_action: None,
            icon: None,
            has_submenu: false,
        }
    }

    /// 设置行尾快捷操作按钮。
    ///
    /// 行尾操作不会关闭菜单，便于在标签下拉菜单里连续关闭多个标签。
    pub(crate) fn with_trailing_action(mut self, action: MenuAction) -> Self {
        self.trailing_action = Some(action);
        self
    }

    /// 标记菜单项为当前选中项。
    pub(crate) fn selected(mut self, is_selected: bool) -> Self {
        self.is_selected = is_selected;
        self
    }

    /// 设置菜单项图标。
    pub(crate) fn with_icon(mut self, icon: ArgusIcon) -> Self {
        self.icon = Some(icon);
        self
    }

    /// 标记菜单项为破坏性操作。
    pub(crate) fn danger(mut self) -> Self {
        self.is_danger = true;
        self
    }

    /// 标记菜单项会展开二级菜单。
    pub(crate) fn with_submenu(mut self) -> Self {
        self.has_submenu = true;
        self
    }
}

/// 渲染当前活动菜单；由主窗口根节点叠加调用。
///
/// 参数说明：
/// - `app`：应用状态，用于读取菜单类型、主题与滚动句柄。
/// - `cx`：应用上下文，用于绑定菜单关闭与动作回调。
///
/// 返回值：覆盖全窗口的透明命中层与定位菜单；没有菜单时返回空容器。
pub(crate) fn render_active_menu(app: &ArgusApp, cx: &mut Context<ArgusApp>) -> impl IntoElement {
    let Some(active_menu) = app.active_menu.clone() else {
        return div().into_any_element();
    };

    let entry_count = app.active_menu_entries().len();
    let menu_width = match active_menu.kind {
        ActiveMenuKind::TabContext { .. } => TAB_CONTEXT_MENU_WIDTH,
        ActiveMenuKind::TabOverflow => TAB_OVERFLOW_MENU_WIDTH,
        ActiveMenuKind::SearchResultsPanel => SEARCH_RESULTS_MENU_WIDTH,
        ActiveMenuKind::SourceTree { .. } => SOURCE_TREE_CONTEXT_MENU_WIDTH,
        ActiveMenuKind::SourceTreeAssistantPicker { .. } => SOURCE_ASSISTANT_PICKER_MENU_WIDTH,
        ActiveMenuKind::ConnectionTree { .. } => CONNECTION_TREE_CONTEXT_MENU_WIDTH,
        ActiveMenuKind::ConnectionLinkCreate => CONNECTION_LINK_CREATE_MENU_WIDTH,
        ActiveMenuKind::TerminalContext { .. } => TERMINAL_CONTEXT_MENU_WIDTH,
        ActiveMenuKind::RemoteFileEntry { .. } => REMOTE_FILE_ENTRY_CONTEXT_MENU_WIDTH,
        ActiveMenuKind::RepositoryVersions { .. } => REPOSITORY_VERSION_MENU_WIDTH,
    };
    let menu_height =
        (entry_count as f32 * MENU_ROW_HEIGHT).clamp(MENU_ROW_HEIGHT, MENU_MAX_HEIGHT);
    let scroll_handle = app.tab_menu_scroll.clone();
    let theme = app.theme.clone();

    div()
        .id("active-context-menu-layer")
        .absolute()
        .size_full()
        .occlude()
        .bg(rgba(0x00000000))
        .on_click(cx.listener(|app, _, _, cx| {
            cx.stop_propagation();
            app.close_active_menu();
            cx.notify();
        }))
        .child(
            anchored()
                .position(active_menu.anchor)
                .anchor(Corner::TopLeft)
                .snap_to_window_with_margin(px(MENU_WINDOW_MARGIN))
                .child(render_menu_panel(
                    entry_count,
                    menu_width,
                    menu_height,
                    scroll_handle,
                    &theme,
                    cx,
                )),
        )
        .into_any_element()
}

/// 渲染菜单容器，内部统一使用固定行高虚拟列表承载条目。
fn render_menu_panel(
    entry_count: usize,
    menu_width: f32,
    menu_height: f32,
    scroll_handle: UniformListScrollHandle,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> impl IntoElement {
    let panel_background = theme.content;
    let panel_border = theme.border;

    div()
        .id("context-menu-panel")
        .w(px(menu_width))
        .h(px(menu_height))
        .rounded(px(6.0))
        .border_1()
        .border_color(rgb(panel_border))
        .bg(rgb(panel_background))
        .shadow_lg()
        .overflow_hidden()
        .occlude()
        .on_click(cx.listener(|_, _, _, cx| {
            cx.stop_propagation();
        }))
        .child(
            uniform_list(
                "context-menu-list",
                entry_count,
                cx.processor(move |app, range: Range<usize>, _window, cx| {
                    let entries = app.active_menu_entries();
                    let theme = app.theme.clone();

                    entries[range]
                        .iter()
                        .cloned()
                        .map(|entry| {
                            render_menu_entry(entry, menu_width, &theme, cx).into_any_element()
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .size_full()
            .block_mouse_except_scroll()
            .track_scroll(scroll_handle),
        )
}

/// 渲染单个菜单项；点击后交给应用状态执行对应动作。
fn render_menu_entry(
    entry: MenuEntry,
    menu_width: f32,
    theme: &AppTheme,
    cx: &mut Context<ArgusApp>,
) -> impl IntoElement {
    let action = entry.action.clone();
    let trailing_action = entry.trailing_action.clone();
    let app_entity = cx.entity();
    let background = if entry.is_selected {
        theme.current_line
    } else {
        theme.content
    };
    let hover_background = theme.current_line;
    let foreground = if entry.is_danger {
        theme.error
    } else {
        theme.foreground
    };

    div()
        .id(SharedString::from(format!(
            "context-menu-entry-{}",
            entry.action.id_suffix()
        )))
        .w(px(menu_width))
        .h(px(MENU_ROW_HEIGHT))
        .px(px(MENU_ENTRY_HORIZONTAL_PADDING))
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .occlude()
        .bg(rgb(background))
        .hover(move |this| this.bg(rgb(hover_background)))
        .text_size(px(12.5))
        .text_color(rgb(foreground))
        .when_some(entry.icon, |this, icon| {
            let icon_color = if entry.is_danger {
                theme.error
            } else {
                theme.foreground_muted
            };
            this.child(
                div()
                    .w(px(16.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(render_icon(icon, icon_color, 14.0)),
            )
        })
        .child(div().flex_1().truncate().child(entry.label))
        .when(entry.has_submenu, |this| {
            this.child(render_icon(ArgusIcon::Expand, theme.foreground_muted, 12.0))
        })
        .when_some(trailing_action, |this, trailing_action| {
            let trailing_entity = app_entity.clone();
            let trailing_suffix = trailing_action.id_suffix();
            this.child(
                div()
                    .flex_none()
                    .debug_selector(move || format!("context-menu-trailing-{trailing_suffix}"))
                    .child(render_icon_button(
                        SharedString::from(format!(
                            "context-menu-trailing-{}-button",
                            trailing_action.id_suffix()
                        )),
                        ArgusIcon::Close,
                        "关闭标签",
                        false,
                        IconButtonSize::Tiny,
                        theme,
                        move |_, _, cx| {
                            // 阻止冒泡，避免同时触发条目的激活动作。
                            cx.stop_propagation();
                            let action = trailing_action.clone();
                            trailing_entity.update(cx, |app, cx| {
                                app.handle_menu_trailing_action_with_context(action, None, cx);
                                cx.notify();
                            });
                        },
                    )),
            )
        })
        .on_click(cx.listener(move |app, _, window, cx| {
            cx.stop_propagation();
            app.handle_menu_action_with_context(action.clone(), Some(window), cx);
            cx.notify();
        }))
}
