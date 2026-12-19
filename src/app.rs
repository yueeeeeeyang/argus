//! 文件职责：维护 Argus 应用状态、来源加载状态和界面展示数据。
//! 创建日期：2026-06-09
//! 修改日期：2026-10-29
//! 作者：Argus 开发团队
//! 主要功能：提供工作区切换、真实来源树、日志阅读、Jstack/Runtime、AI 日志分析及远程连接状态。

mod assistant_actions;
#[cfg(test)]
mod log_pipeline_tests;
mod log_search_actions;
mod log_text;
#[cfg(test)]
mod paged_drag_tests;
mod placeholder_data;
mod remote;
mod settings_actions;
mod source_picker_actions;
mod source_search_actions;
mod text_input_actions;

mod constants;
mod jstack_actions;
#[cfg(test)]
mod jstack_filter_tests;
mod jstack_state;
mod log_state;
mod menu_actions;
mod remote_state;
mod runtime_actions;
mod runtime_state;
mod runtime_view_actions;
mod search_state;
mod source_tree_actions;
mod types;

pub(crate) use constants::*;
pub(crate) use jstack_state::*;
pub(crate) use log_state::*;
pub(crate) use remote_state::*;
pub(crate) use runtime_state::*;
pub(crate) use search_state::*;
pub(crate) use types::*;

use std::borrow::{Borrow, Cow};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use crate::analysis::jstack::{
    JstackAnalysisResult, JstackAnalysisTarget, JstackThreadDetail, JstackThreadFilter,
    JstackThreadState, analyze_jstack_targets,
};
use crate::analysis::runtime::{
    RuntimeAnalysisFilterRows, RuntimeAnalysisResult, RuntimeAnalysisTarget,
    RuntimeAnalysisTargetKind, RuntimeSqlAnalysisRows, analyze_runtime_targets,
    build_runtime_analysis_filter_rows, build_runtime_sql_analysis_rows,
    parse_runtime_analysis_filter_criteria,
};
use crate::config::app_config::{
    MAX_LOG_SIZE_MB_MAX, MAX_LOG_SIZE_MB_MIN, normalize_max_log_size_mb,
};
use crate::config::{AppConfig, ConfigManager, JstackThreadFilterRule};
use crate::highlight::HighlightLanguage;
use crate::infra::perf::PerfSpan;
use crate::infra::text_selection::{
    TextSelectionGranularity, character_count, insert_text_at_character_index,
    remove_character_range, replace_character_range, slice_character_range, word_range_at,
};
#[cfg(test)]
use crate::loader::SourceMetadata;
use crate::loader::archive::{
    ArchivePasswordError, ArchivePasswordErrorKind, ArchivePasswordKey, ArchivePasswordStore,
    find_archive_password_error,
};
use crate::loader::{
    SourceId, SourceKind, SourceLocation, SourceRegistry, SourceTreeNode, SourceTreeScanResult,
    SourceTreeScanner,
};
use crate::log_io::log_file_reader::{
    LogFileReader, LogOpenState, LogReaderHandle, OpenLogRequest,
};
use crate::log_io::preview::LogPreview;
use crate::platform::open_with_registration::RegistrationStatus;
use crate::remote::connection::ConnectionNodeId;
use crate::remote::remote_file::RemoteFileSessionState;
use crate::remote::terminal::{TerminalSelectionAutoscroll, TerminalSessionState};
use crate::theme::{AppTheme, ThemeManager, ThemeOption};
use crate::ui::ai_settings_editor::AiSettingsEditor;
use crate::ui::assistant_tab::AssistantTab;
use crate::ui::components::context_menu::{ActiveMenu, ActiveMenuKind, MenuAction, MenuEntry};
use crate::ui::connection_dialog::{
    ConnectionCredentialWindow, ConnectionDirectoryWindow, ConnectionLinkWindow,
};
use crate::ui::jstack_analysis_view::JstackCellHoverPreview;
use crate::ui::jstack_thread_detail_window::JstackThreadDetailWindow;
use crate::ui::main_window;
use crate::ui::settings_window::JstackFilterRuleEditorWindow;
use crate::ui::source_picker::SourcePickerWindow;
use chrono::{Local, NaiveDate, TimeZone, Timelike};
use gpui::{
    AppContext, Bounds, ClipboardItem, Context, Entity, IntoElement, Keystroke, Pixels, Point,
    Render, Subscription, Timer, TitlebarOptions, Window, WindowBounds, WindowHandle,
    WindowOptions, point, px, size,
};
use gpui::{ScrollHandle, ScrollStrategy, UniformListScrollHandle};
pub(crate) use log_text::paged_log_horizontal_max_scroll;
#[cfg(test)]
use log_text::{log_text_range_for_granularity, merge_log_text_ranges};
#[cfg(test)]
use placeholder_data::placeholder_source_registry;
pub(crate) use source_picker_actions::{
    ExternalSourceTrigger, SourcePickerSortDirection, SourcePickerSortKey, SourcePickerState,
};

/// 兼容 UI 层既有命名：Runtime SQL 分析缓存使用的过滤快照。
pub(crate) use crate::analysis::runtime::RuntimeAnalysisFilterSnapshot as RuntimeSqlAnalysisFilterSnapshot;

/// 根据日志总行数计算行号栏宽度。
///
/// 参数说明：
/// - `line_count`：当前日志文档的总行数。
///
/// 返回值：可直接用于日志渲染和鼠标命中的行号栏像素宽度。
pub(crate) fn log_viewer_line_number_width(line_count: usize) -> f32 {
    let display_line_count = line_count.max(1);
    let digits = display_line_count.ilog10() as f32 + 1.0;
    (digits * LOG_VIEWER_LINE_NUMBER_DIGIT_WIDTH + LOG_VIEWER_LINE_NUMBER_PADDING).clamp(
        LOG_VIEWER_LINE_NUMBER_MIN_WIDTH,
        LOG_VIEWER_LINE_NUMBER_MAX_WIDTH,
    )
}

/// 订阅主应用主题变化，主题切换时回调 `apply` 更新视图状态并刷新渲染。
///
/// 用于替代各独立窗口中重复的 `cx.observe(&app, |view, app_entity, cx| { view.theme = ...app.theme.clone(); cx.notify(); })` 样板。
///
/// 参数说明：
/// - `cx`：当前视图上下文。
/// - `app`：主应用实体。
/// - `initial_theme`：创建视图时由主应用传入的主题快照。
/// - `apply`：主题变化时更新视图状态的回调，参数为视图、最新主题、上下文。
///
/// 返回值：主题订阅句柄，需由调用者持有以保持订阅存活。
pub(crate) fn observe_app_theme<V: 'static>(
    cx: &mut Context<V>,
    app: &Entity<ArgusApp>,
    initial_theme: AppTheme,
    apply: impl Fn(&mut V, &AppTheme, &mut Context<V>) + 'static,
) -> Subscription {
    // 独立窗口常在 `ArgusApp::update` 内创建，此时立即 `app.read(cx)` 会重入借用同一实体并 panic。
    // 初始主题由调用方的 `&mut ArgusApp` 直接传入，后续 notify 才在观察回调内安全读取。
    let mut observed_theme = initial_theme;
    cx.observe(app, move |view, app_entity, cx| {
        let theme = app_entity.read_with(cx, |app, _| app.theme.clone());
        if theme == observed_theme {
            return;
        }
        observed_theme = theme.clone();
        apply(view, &theme, cx);
        cx.notify();
    })
}

/// 将日志原文转换为阅读区展示文本。
///
/// 参数说明：
/// - `text`：读取器返回的原始单行日志文本。
///
/// 返回值：没有制表符时借用原文本；存在制表符时返回已展开为 4 个空格的新字符串。
pub(crate) fn log_viewer_display_text(text: &str) -> Cow<'_, str> {
    if text.contains('\t') {
        Cow::Owned(text.replace('\t', LOG_VIEWER_TAB_DISPLAY_SPACES))
    } else {
        Cow::Borrowed(text)
    }
}

/// 压缩包密码提交后需要重试的用户动作。
#[derive(Clone, Debug)]
pub(crate) enum ArchivePasswordRetryAction {
    /// 输入密码后向当前工作目录追加物化该加密压缩包并重扫其顶层目录。
    ReloadArchiveNode {
        /// 需要解锁的加密压缩包占位节点 ID。
        source_id: SourceId,
    },
}

/// 压缩包密码输入弹窗状态；密码只保存在进程内缓存，不写入配置。
#[derive(Clone, Debug)]
pub(crate) struct ArchivePasswordPromptState {
    /// 底层压缩包适配器报告的密码错误。
    pub error: ArchivePasswordError,
    /// 密码输入框状态。
    pub input: TextInputState,
    /// 用户提交密码后需要重试的原始动作。
    pub retry_action: ArchivePasswordRetryAction,
    /// 弹窗中的额外错误提示。
    pub message: Option<String>,
}

/// 返回单行输入框当前选区；无有效选区时返回 `None`。
fn input_selection_range(input: &TextInputState) -> Option<std::ops::Range<usize>> {
    input.selection_range()
}

/// Skill 管理分区最近一次操作结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SkillManagementMessage {
    /// 展示文本。
    pub text: String,
    /// 是否为失败结果；失败用错误色展示。
    pub is_failure: bool,
}

impl SkillManagementMessage {
    /// 构造成功消息。
    pub(crate) fn success(text: String) -> Self {
        Self {
            text,
            is_failure: false,
        }
    }

    /// 构造失败消息。
    pub(crate) fn failure(text: String) -> Self {
        Self {
            text,
            is_failure: true,
        }
    }
}

/// Argus 根视图状态，驱动界面、真实来源加载和本地 UI 行为。
pub(crate) struct ArgusApp {
    /// 应用运行期配置。
    pub config: AppConfig,
    /// 应用配置管理器，负责读取和保存 `~/.argus/settings.toml`。
    pub config_manager: ConfigManager,
    /// 主题管理器，负责从内置和用户 TOML 主题生成运行时主题令牌。
    pub theme_manager: ThemeManager,
    /// 当前活动工作区。
    pub workspace: Workspace,
    /// 用户点击未实现操作后的占位提示。
    pub placeholder_notice: String,
    /// 最近一次来源加载失败或带警告的摘要；内容区空状态展示，新加载开始时清空。
    pub source_load_notice: Option<String>,
    /// 当前主题令牌。
    pub theme: AppTheme,
    /// 真实来源注册表，维护节点、父子关系和可见索引。
    pub source_registry: SourceRegistry,
    /// 是否已经加载过真实来源；用于首次加载替换启动样例。
    pub has_loaded_real_sources: bool,
    /// 是否正在加载来源。
    pub is_source_loading: bool,
    /// 当前来源完整加载的最新进度快照，用于内容区展示正在处理的位置；加载结束后清空。
    pub source_load_progress: Option<crate::loader::SourceTreeScanProgress>,
    /// 单文件工作副本完成前的只读首屏，不注册为正式日志。
    pub source_preview: Option<LogPreview>,
    /// 当前来源完整加载的取消令牌；新加载请求到来时取消在途任务。
    pub source_load_cancellation: Option<tokio_util::sync::CancellationToken>,
    /// 来源完整加载 generation，用于丢弃被取消任务的过期结果和进度。
    pub source_load_generation: usize,
    /// 密码重试独立于完整加载；来源替换时统一取消，阻止旧子树回填。
    pub archive_retry_cancellations: HashMap<SourceId, tokio_util::sync::CancellationToken>,
    /// 来源树虚拟列表滚动句柄。
    pub source_tree_scroll: UniformListScrollHandle,
    /// 来源树自定义滚动条拖拽时鼠标在 thumb 内的相对位置。
    pub source_scrollbar_drag_position: Option<Point<Pixels>>,
    /// 来源树搜索工具栏是否处于输入模式。
    pub is_source_tree_search_open: bool,
    /// 来源树搜索框通用输入状态，仅过滤已加载的日志候选节点。
    pub source_tree_search_input: TextInputState,
    /// 来源树搜索框显隐动画序号，每次开关递增以重启动画。
    pub source_tree_search_animation_generation: usize,
    /// 来源树过滤后的可见节点 ID，包含命中日志和必要祖先目录。
    pub filtered_source_ids: Vec<SourceId>,
    /// 链接树虚拟列表滚动句柄。
    pub connection_tree_scroll: UniformListScrollHandle,
    /// 当前选中的链接目录、SSH 链接或 SMB 链接节点。
    pub selected_connection_node_id: Option<ConnectionNodeId>,
    /// 链接树搜索工具栏是否处于输入模式。
    pub is_connection_tree_search_open: bool,
    /// 链接树过滤输入框状态。
    pub connection_tree_search_input: TextInputState,
    /// 当前打开的链接工作区弹窗。
    pub connection_dialog: Option<ConnectionDialogState>,
    /// 新增或编辑链接目录模态框子视图。
    pub connection_directory_modal: Option<Entity<ConnectionDirectoryWindow>>,
    /// 新增或编辑链接模态框子视图。
    pub connection_link_modal: Option<Entity<ConnectionLinkWindow>>,
    /// 共用凭据管理模态框子视图。
    pub connection_credential_modal: Option<Entity<ConnectionCredentialWindow>>,
    /// 当前进程内已输入的压缩包密码；只保存在内存，不写入配置文件。
    pub archive_passwords: ArchivePasswordStore,
    /// 压缩包密码输入弹窗状态；为空表示当前不需要用户输入密码。
    pub archive_password_prompt: Option<ArchivePasswordPromptState>,
    /// 自定义日志来源选择器状态，用于替代系统路径选择器。
    pub source_picker: SourcePickerState,
    /// 日志来源选择器模态框子视图。
    pub source_picker_modal: Option<Entity<SourcePickerWindow>>,
    /// AI 模型与日志类型配置编辑器模态框。
    pub ai_settings_editor_modal: Option<Entity<AiSettingsEditor>>,
    /// 智能助手标签页实体，按会话 ID 独立保存。
    pub assistant_tabs: HashMap<usize, Entity<AssistantTab>>,
    /// 日志读取状态，以来源 ID 为键复用已打开的 reader。
    pub log_read_states: HashMap<SourceId, LogOpenState>,
    /// 当前已物化的日志工作目录根；随来源替换而失效，由加载流程负责删除。
    pub source_workspace_root: Option<std::path::PathBuf>,
    /// 持有当前工作目录的存活租约，防止其他实例的启动清扫删除活跃来源。
    pub source_workspace_lease: Option<Arc<crate::loader::workspace::WorkspaceLease>>,
    /// 主窗口关闭时删除工作目录的钩子是否已注册，避免每帧重复注册。
    pub has_registered_workspace_close_guard: bool,
    /// 日志读取 generation，用于丢弃后台任务返回的过期结果。
    pub log_reader_generations: HashMap<SourceId, usize>,
    /// 全局读取序号不随标签或来源清理重置，避免旧任务命中新任务的 generation。
    pub log_reader_generation_counter: usize,
    /// 每个日志 tab 的滚动、选区和焦点状态。
    pub log_tab_view_states: HashMap<usize, LogTabViewState>,
    /// 日志正文滚动条拖拽状态。
    pub log_scrollbar_drag: Option<LogScrollbarDrag>,
    /// 日志文本拖拽选择的自动滚动状态。
    pub log_selection_autoscroll: Option<LogSelectionAutoscroll>,
    /// 拖拽选择自动滚动逐帧循环是否已注册，避免重复注册。
    pub log_selection_autoscroll_loop_active: bool,
    /// 日志搜索对话框、搜索任务和结果面板状态。
    pub log_search: LogSearchState,
    /// Jstack 线程日志分析页签状态表。
    pub jstack_analyses: HashMap<usize, JstackAnalysisState>,
    /// 下一个 Jstack 分析 ID。
    pub next_jstack_analysis_id: usize,
    /// Runtime 请求日志分析页签状态表。
    pub runtime_analyses: HashMap<usize, RuntimeAnalysisState>,
    /// 下一个 Runtime 分析 ID。
    pub next_runtime_analysis_id: usize,
    /// SSH 终端会话状态表。
    pub terminal_sessions: HashMap<usize, TerminalSessionState>,
    /// 下一个 SSH 终端会话 ID。
    pub next_terminal_session_id: usize,
    /// 终端拖拽选择的自动滚动状态。
    pub terminal_selection_autoscroll: Option<TerminalSelectionAutoscroll>,
    /// 终端拖拽选择自动滚动逐帧循环是否已注册，避免重复注册。
    pub terminal_selection_autoscroll_loop_active: bool,
    /// 远程文件管理会话状态表。
    pub remote_file_sessions: HashMap<usize, RemoteFileSessionState>,
    /// 下一个远程文件管理会话 ID。
    pub next_remote_file_session_id: usize,
    /// RDP 远程桌面会话状态表。
    pub rdp_sessions: HashMap<usize, crate::remote::rdp::RdpSessionState>,
    /// 下一个 RDP 会话 ID。
    pub next_rdp_session_id: usize,
    /// 无 Context 的关闭入口暂存最后一帧，在下一次主窗口渲染时回收 GPU 纹理。
    pub pending_rdp_image_drops: Vec<Arc<gpui::RenderImage>>,
    /// 最近接收输入的 RDP 会话，用于在失焦或任何标签切换路径释放按键。
    pub rdp_input_session_id: Option<usize>,
    /// 主窗口持有的 RDP 焦点和激活状态订阅，避免逐帧重复注册。
    pub rdp_input_subscriptions: Vec<gpui::Subscription>,
    /// 当前打开的远程文件管理弹窗。
    pub remote_file_dialog: Option<RemoteFileDialogState>,
    /// 远程文件预览窗口及自动重试状态，按文件管理会话 ID 复用。
    pub remote_file_previews: HashMap<usize, RemoteFilePreviewState>,
    /// 下一个远程文件预览请求 ID。
    pub next_remote_file_preview_request_id: u64,
    /// 当前 Jstack 频率方块的内部悬浮气泡数据。
    pub jstack_cell_hover_preview: Option<JstackCellHoverPreview>,
    /// 来源树中用于“选中文件搜索”的多选日志节点。
    pub selected_search_source_ids: BTreeSet<SourceId>,
    /// 来源树 Shift 范围选择锚点。
    pub last_source_selection_anchor: Option<SourceId>,
    /// 当前打开的标签页。
    pub tabs: Vec<ArgusTab>,
    /// 当前激活的标签 ID；没有打开任何标签时为 `None`。
    pub active_tab_id: Option<usize>,
    /// 下一个占位标签 ID。
    pub next_tab_id: usize,
    /// 当前鼠标悬停的标签 ID，用于控制未激活标签的边框和关闭按钮。
    pub hovered_tab_id: Option<usize>,
    /// 当前打开的上下文菜单或下拉菜单。
    pub active_menu: Option<ActiveMenu>,
    /// 标签菜单滚动句柄，用于多标签溢出菜单的固定高度滚动。
    pub tab_menu_scroll: UniformListScrollHandle,
    /// 来源侧栏是否折叠。
    pub is_source_panel_collapsed: bool,
    /// 日志来源侧栏当前宽度，标题栏左段与内容区侧栏共用。
    pub source_panel_width: f32,
    /// 链接工作区侧栏当前宽度；与日志来源侧栏独立，默认使用最小可用宽度。
    pub connection_source_panel_width: f32,
    /// 是否正在拖拽来源侧栏分割线。
    pub is_source_panel_resizing: bool,
    /// 鼠标是否悬停在来源侧栏分割线命中区。
    pub is_source_resizer_hovered: bool,
    /// 开始拖拽时鼠标的窗口横坐标。
    pub source_resize_start_x: f32,
    /// 开始拖拽时来源侧栏宽度。
    pub source_resize_start_width: f32,
    /// 来源侧栏宽度动画序号，每次收起或展开递增以重启动画。
    pub source_panel_animation_generation: usize,
    /// 来源侧栏动画起始宽度。
    pub source_panel_animation_from_width: f32,
    /// 来源侧栏动画目标宽度。
    pub source_panel_animation_to_width: f32,
    /// 当前选择的主题 ID；内置和用户主题都使用 TOML 文件名。
    pub selected_theme_id: String,
    /// 设置模态框主题下拉框是否展开。
    pub is_theme_dropdown_open: bool,
    /// 设置模态框“快搜关键字”输入框状态。
    pub settings_quick_keywords_input: TextInputState,
    /// 设置模态框是否处于打开状态。
    pub is_settings_modal_open: bool,
    /// 设置模态框左侧导航当前选中的分类。
    pub selected_settings_section: SettingsSection,
    /// Skill 管理分区最近一次操作结果；设置弹窗遮住主窗口状态栏，反馈必须在分区内展示。
    pub skill_management_message: Option<SkillManagementMessage>,
    /// Jstack 过滤规则编辑器是否处于打开状态。
    pub is_jstack_filter_rule_editor_open: bool,
    /// Jstack 过滤规则编辑器窗口句柄，用于从设置页重复点击时置前已有编辑器。
    pub jstack_filter_rule_editor_handle: Option<WindowHandle<JstackFilterRuleEditorWindow>>,
    /// Jstack 过滤规则编辑器草稿；编辑期间只改草稿，保存或关闭窗口时才写回配置。
    pub jstack_filter_rule_editor_draft: Option<JstackFilterRuleDraft>,
    /// 每条 Jstack 过滤规则的命中行数，与配置规则列表等长对齐，供设置页徽标展示。
    pub jstack_filter_rule_hit_counts: Vec<usize>,
    /// 上次实际应用到可见行缓存的过滤规则快照，用于识别配置是否变化、避免重复重建。
    pub applied_jstack_thread_filter_rules: Vec<JstackThreadFilterRule>,
    /// 系统“用 Argus 打开”右键菜单注册状态。
    pub open_with_registration_status: RegistrationStatus,
    /// 是否正在执行系统右键菜单注册或卸载任务。
    pub is_open_with_registration_busy: bool,
    /// 系统右键菜单注册最近一次操作提示。
    pub open_with_registration_message: Option<String>,
    /// 日志内容区字号，仅影响主阅读区域。
    pub log_content_font_size: f32,
    /// 设置页编码选项。
    pub selected_encoding: String,
    /// 主窗口输入框真实焦点句柄；首次渲染时创建，测试环境可保持为空。
    pub input_focus_handles: Option<AppInputFocusHandles>,
}

impl ArgusApp {
    /// 创建界面占位版应用状态。
    pub(crate) fn new() -> Self {
        Self::new_with_config_manager(ConfigManager::default())
    }

    /// 使用指定配置管理器创建应用状态，测试可借此隔离真实用户配置目录。
    pub(crate) fn new_with_config_manager(config_manager: ConfigManager) -> Self {
        let (mut config, mut config_warning) = config_manager.load_with_warning();
        // 缓存目录必须从当前设置文件所在目录派生，确保测试或便携配置不会清理真实用户缓存。
        let git_cache_root = config_manager
            .settings_path()
            .parent()
            .map(crate::config::paths::argus_git_repositories_dir_from_config)
            .unwrap_or_else(crate::config::paths::argus_git_repositories_dir);
        let valid_git_link_ids = config
            .connections
            .links
            .iter()
            .filter(|link| {
                link.protocol() == Some(crate::remote::connection::ConnectionLinkKind::Git)
            })
            .map(|link| link.id)
            .collect::<BTreeSet<_>>();
        if let Err(error) =
            crate::remote::git::cleanup_orphaned_git_caches(&git_cache_root, &valid_git_link_ids)
        {
            config_warning.get_or_insert_with(|| format!("清理孤立 Git 缓存失败：{error}"));
        }
        let theme_manager = ThemeManager::load_default();
        let selected_theme_id = theme_manager.resolve_theme_id(&config.appearance.theme_mode);
        let theme = theme_manager.theme_for_id(&selected_theme_id);
        let log_content_font_size = config
            .appearance
            .log_content_font_size
            .clamp(LOG_CONTENT_FONT_SIZE_MIN, LOG_CONTENT_FONT_SIZE_MAX);
        let selected_encoding = config.encoding.selected.clone();
        let quick_keywords_input_value = config.log_search.quick_keywords.clone();
        config.appearance.theme_mode = selected_theme_id.clone();
        config.appearance.log_content_font_size = log_content_font_size;
        Self {
            config,
            config_manager,
            theme_manager,
            workspace: Workspace::LogAnalysis,
            placeholder_notice: config_warning.unwrap_or_else(|| "请选择日志来源".to_string()),
            source_load_notice: None,
            theme,
            source_registry: SourceRegistry::new(),
            has_loaded_real_sources: false,
            is_source_loading: false,
            source_load_progress: None,
            source_preview: None,
            source_load_cancellation: None,
            source_load_generation: 0,
            archive_retry_cancellations: HashMap::new(),
            source_tree_scroll: UniformListScrollHandle::new(),
            source_scrollbar_drag_position: None,
            is_source_tree_search_open: false,
            source_tree_search_input: TextInputState::default(),
            source_tree_search_animation_generation: 0,
            filtered_source_ids: Vec::new(),
            connection_tree_scroll: UniformListScrollHandle::new(),
            selected_connection_node_id: None,
            is_connection_tree_search_open: false,
            connection_tree_search_input: TextInputState::default(),
            connection_dialog: None,
            connection_directory_modal: None,
            connection_link_modal: None,
            connection_credential_modal: None,
            archive_passwords: ArchivePasswordStore::default(),
            archive_password_prompt: None,
            source_picker: SourcePickerState::default(),
            source_picker_modal: None,
            ai_settings_editor_modal: None,
            assistant_tabs: HashMap::new(),
            log_read_states: HashMap::new(),
            source_workspace_root: None,
            source_workspace_lease: None,
            has_registered_workspace_close_guard: false,
            log_reader_generations: HashMap::new(),
            log_reader_generation_counter: 0,
            log_tab_view_states: HashMap::new(),
            log_scrollbar_drag: None,
            log_selection_autoscroll: None,
            log_selection_autoscroll_loop_active: false,
            log_search: LogSearchState::default(),
            jstack_analyses: HashMap::new(),
            next_jstack_analysis_id: 1,
            runtime_analyses: HashMap::new(),
            next_runtime_analysis_id: 1,
            terminal_sessions: HashMap::new(),
            next_terminal_session_id: 1,
            terminal_selection_autoscroll: None,
            terminal_selection_autoscroll_loop_active: false,
            remote_file_sessions: HashMap::new(),
            next_remote_file_session_id: 1,
            rdp_sessions: HashMap::new(),
            next_rdp_session_id: 1,
            pending_rdp_image_drops: Vec::new(),
            rdp_input_session_id: None,
            rdp_input_subscriptions: Vec::new(),
            remote_file_dialog: None,
            remote_file_previews: HashMap::new(),
            next_remote_file_preview_request_id: 1,
            jstack_cell_hover_preview: None,
            selected_search_source_ids: BTreeSet::new(),
            last_source_selection_anchor: None,
            // 启动时不创建任何标签：没有选择日志就没有标签页。
            tabs: Vec::new(),
            active_tab_id: None,
            next_tab_id: 1,
            hovered_tab_id: None,
            active_menu: None,
            tab_menu_scroll: UniformListScrollHandle::new(),
            // 启动时没有任何标签，按欢迎态默认收起来源侧栏，让内容面板撑满窗口。
            is_source_panel_collapsed: true,
            source_panel_width: SOURCE_PANEL_DEFAULT_WIDTH,
            connection_source_panel_width: SOURCE_PANEL_MIN_WIDTH,
            is_source_panel_resizing: false,
            is_source_resizer_hovered: false,
            source_resize_start_x: 0.0,
            source_resize_start_width: SOURCE_PANEL_DEFAULT_WIDTH,
            source_panel_animation_generation: 0,
            // 启动即欢迎态：动画端点从收起宽度开始，避免首帧闪出侧栏。
            source_panel_animation_from_width: 0.0,
            source_panel_animation_to_width: 0.0,
            selected_theme_id,
            is_theme_dropdown_open: false,
            settings_quick_keywords_input: TextInputState::from_value(quick_keywords_input_value),
            is_settings_modal_open: false,
            skill_management_message: None,
            selected_settings_section: SettingsSection::default(),
            is_jstack_filter_rule_editor_open: false,
            jstack_filter_rule_editor_handle: None,
            jstack_filter_rule_editor_draft: None,
            jstack_filter_rule_hit_counts: Vec::new(),
            applied_jstack_thread_filter_rules: Vec::new(),
            open_with_registration_status: RegistrationStatus::Unknown("尚未检查".to_string()),
            is_open_with_registration_busy: false,
            open_with_registration_message: None,
            log_content_font_size,
            selected_encoding,
            input_focus_handles: None,
        }
    }

    /// 确保主窗口输入框焦点句柄已创建，并返回可复制的句柄集合。
    pub(crate) fn ensure_input_focus_handles(
        &mut self,
        cx: &mut Context<Self>,
    ) -> AppInputFocusHandles {
        if self.input_focus_handles.is_none() {
            self.input_focus_handles = Some(AppInputFocusHandles {
                root: cx.focus_handle(),
                source_tree_search: cx.focus_handle(),
                connection_tree_search: cx.focus_handle(),
                remote_file_address: cx.focus_handle(),
                remote_file_rename_name: cx.focus_handle(),
                archive_password: cx.focus_handle(),
                settings_quick_keywords: cx.focus_handle(),
                terminal: cx.focus_handle(),
                rdp: cx.focus_handle(),
                jstack_analysis: cx.focus_handle(),
                runtime_analysis: cx.focus_handle(),
                runtime_filter_keyword: cx.focus_handle(),
                runtime_filter_username: cx.focus_handle(),
                runtime_filter_start_time: cx.focus_handle(),
                runtime_filter_end_time: cx.focus_handle(),
                runtime_time_picker: cx.focus_handle(),
            });
        }
        self.input_focus_handles
            .as_ref()
            .expect("主窗口输入框焦点句柄应已初始化")
            .clone()
    }

    /// 切换标题栏工作区入口，并更新状态提示。
    pub(crate) fn switch_workspace(&mut self, workspace: Workspace) {
        self.workspace = workspace;
        self.sync_source_panel_animation_to_current_width();
        if workspace == Workspace::Connections && self.is_source_panel_collapsed {
            self.toggle_source_panel();
        }
        self.sync_source_panel_welcome_state();
        self.placeholder_notice = match workspace {
            Workspace::LogAnalysis => "已切换到日志分析占位工作区".to_string(),
            Workspace::Connections => "已切换到链接工作区".to_string(),
        };
    }

    /// 持久化当前配置；失败时只更新提示，不回滚已经生效的 UI 状态。
    fn persist_config_or_report(&mut self) {
        if let Err(error) = self.config_manager.save(&self.config) {
            self.placeholder_notice = format!("{}；设置保存失败：{error}", self.placeholder_notice);
        }
    }

    pub(crate) fn mark_placeholder_action(&mut self, action_name: &str) {
        self.placeholder_notice = format!("{action_name} 功能暂未实现，仅保留界面占位");
    }

    /// 返回当前激活标签页标题。
    pub(crate) fn active_tab_title(&self) -> &str {
        self.tabs
            .iter()
            .find(|tab| Some(tab.id) == self.active_tab_id)
            .map(|tab| tab.title.as_str())
            .unwrap_or("未命名日志")
    }

    /// 打开自定义跨平台来源选择器，后续由选择器确认按钮触发真实加载。
    pub(crate) fn request_load_sources(&mut self, cx: &mut Context<Self>) {
        self.open_source_picker(cx);
    }

    /// 是否已加载至少一个来源节点（目录、日志或压缩包占位）。
    pub(crate) fn has_loaded_log_sources(&self) -> bool {
        !self.source_registry.is_empty()
    }

    /// 是否处于“还没有加载任何日志来源”的欢迎状态（日志工作区且无标签、无来源）。
    ///
    /// 说明：欢迎态默认收起来源侧栏，内容面板撑满窗口；用户仍可用标题栏按钮手动展开。
    /// 已加载来源但未打开标签时不算欢迎态，此时应提示用户从目录树选择日志。
    pub(crate) fn is_log_welcome(&self) -> bool {
        self.workspace == Workspace::LogAnalysis
            && self.tabs.is_empty()
            && !self.has_loaded_log_sources()
    }

    /// 是否已加载来源但尚未打开任何标签（内容区展示“请选择日志”提示）。
    pub(crate) fn is_log_source_selection_pending(&self) -> bool {
        self.workspace == Workspace::LogAnalysis
            && self.tabs.is_empty()
            && self.has_loaded_log_sources()
    }

    /// 按欢迎态/来源浏览态同步侧栏。
    ///
    /// 欢迎态只做收起、不强制展开；已加载来源但无标签时展开目录树，
    /// 让用户可以直接从树中选择日志查看。
    pub(crate) fn sync_source_panel_welcome_state(&mut self) {
        if self.is_log_welcome() {
            if !self.is_source_panel_collapsed {
                self.set_source_panel_collapsed(true);
            }
        } else if self.is_log_source_selection_pending() && self.is_source_panel_collapsed {
            self.set_source_panel_collapsed(false);
        }
    }

    /// 设置来源侧栏折叠状态，并按当前宽度播放展开/收起动画。
    fn set_source_panel_collapsed(&mut self, collapsed: bool) {
        if self.is_source_panel_collapsed == collapsed {
            return;
        }
        let current_width = self.current_source_panel_width();
        self.is_source_panel_collapsed = collapsed;
        self.is_source_panel_resizing = false;
        self.is_source_resizer_hovered = false;
        self.source_panel_animation_generation =
            self.source_panel_animation_generation.wrapping_add(1);
        self.source_panel_animation_from_width = if collapsed { current_width } else { 0.0 };
        self.source_panel_animation_to_width = if collapsed { 0.0 } else { current_width };
    }

    /// 切换来源侧栏折叠状态。
    pub(crate) fn toggle_source_panel(&mut self) {
        let collapsed = !self.is_source_panel_collapsed;
        self.set_source_panel_collapsed(collapsed);
        self.placeholder_notice = if self.is_source_panel_collapsed {
            "已折叠来源侧栏".to_string()
        } else {
            "已展开来源侧栏".to_string()
        };
    }

    /// 返回当前工作区对应的侧栏宽度，日志与链接互不影响。
    pub(crate) fn current_source_panel_width(&self) -> f32 {
        match self.workspace {
            Workspace::Connections => self.connection_source_panel_width,
            Workspace::LogAnalysis => self.source_panel_width,
        }
    }

    /// 更新当前工作区对应的侧栏宽度。
    fn set_current_source_panel_width(&mut self, width: f32) {
        match self.workspace {
            Workspace::Connections => self.connection_source_panel_width = width,
            Workspace::LogAnalysis => self.source_panel_width = width,
        }
    }

    /// 同步侧栏动画端点，避免切换工作区时沿用另一个功能的宽度。
    fn sync_source_panel_animation_to_current_width(&mut self) {
        let current_width = if self.is_source_panel_collapsed {
            0.0
        } else {
            self.current_source_panel_width()
        };
        self.source_panel_animation_from_width = current_width;
        self.source_panel_animation_to_width = current_width;
    }

    /// 开始拖拽来源侧栏分割线，记录初始鼠标位置和宽度。
    pub(crate) fn begin_source_panel_resize(&mut self, pointer_x: f32) {
        self.is_source_panel_resizing = true;
        self.is_source_resizer_hovered = true;
        self.source_resize_start_x = pointer_x;
        self.source_resize_start_width = self.current_source_panel_width();
    }

    /// 更新来源侧栏分割线悬停状态。
    pub(crate) fn set_source_resizer_hovered(&mut self, is_hovered: bool) -> bool {
        if self.is_source_resizer_hovered == is_hovered {
            return false;
        }

        self.is_source_resizer_hovered = is_hovered;
        true
    }

    /// 根据当前鼠标位置更新来源侧栏宽度。
    pub(crate) fn resize_source_panel(&mut self, pointer_x: f32) -> bool {
        if !self.is_source_panel_resizing {
            return false;
        }

        let delta = pointer_x - self.source_resize_start_x;
        let next_width = (self.source_resize_start_width + delta)
            .clamp(SOURCE_PANEL_MIN_WIDTH, SOURCE_PANEL_MAX_WIDTH);
        if (next_width - self.current_source_panel_width()).abs() < 0.5 {
            return false;
        }

        self.set_current_source_panel_width(next_width);
        self.source_panel_animation_from_width = next_width;
        self.source_panel_animation_to_width = next_width;
        true
    }

    /// 结束来源侧栏宽度拖拽，并写入占位状态提示。
    pub(crate) fn finish_source_panel_resize(&mut self) -> bool {
        if !self.is_source_panel_resizing {
            return false;
        }

        self.is_source_panel_resizing = false;
        self.placeholder_notice = format!(
            "来源侧栏宽度已调整为 {:.0}px",
            self.current_source_panel_width()
        );
        true
    }

    /// 打开或聚焦指定日志来源标签页；读取正文由 UI 入口随后触发后台任务。
    pub(crate) fn open_or_focus_log_tab(&mut self, source_id: SourceId) {
        let Some(selected_node) = self.source_registry.node(source_id).cloned() else {
            self.placeholder_notice = "未找到来源节点".to_string();
            return;
        };
        if !selected_node.kind.is_log_candidate() {
            self.placeholder_notice = format!("{} 不是可打开的日志候选", selected_node.label);
            return;
        }

        let path = selected_node.location.display_path();
        if let Some(tab_id) = self
            .tabs
            .iter()
            .find(|tab| {
                matches!(
                    tab.kind,
                    TabKind::LogSource {
                        source_id: existing_id,
                        ..
                    } if existing_id == source_id
                )
            })
            .map(|tab| tab.id)
        {
            self.active_tab_id = Some(tab_id);
            self.ensure_log_tab_view_state(tab_id);
            self.log_read_states
                .entry(source_id)
                .or_insert(LogOpenState::Idle);
            self.sync_source_tree_selection_from_active_tab();
            self.placeholder_notice = format!("已切换到 {path}");
            return;
        }

        // 没有匹配的已有标签时始终新建标签；没有选择日志时也不再保留占位标签。
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(ArgusTab {
            id: tab_id,
            title: selected_node.label.clone(),
            kind: TabKind::LogSource {
                source_id,
                path: path.clone(),
            },
        });
        self.active_tab_id = Some(tab_id);
        self.ensure_log_tab_view_state(tab_id);
        self.log_read_states
            .entry(source_id)
            .or_insert(LogOpenState::Idle);
        self.sync_source_tree_selection_from_active_tab();
        self.placeholder_notice = format!("已打开 {path}，准备读取日志内容");
    }

    /// 为指定日志来源启动后台读取任务；同一来源处于读取中或已就绪时直接复用。
    ///
    /// 参数说明：
    /// - `source_id`：来源树中的日志候选节点 ID。
    /// - `cx`：GPUI 上下文，用于把耗时读取派发到后台线程。
    pub(crate) fn request_open_log_content(&mut self, source_id: SourceId, cx: &mut Context<Self>) {
        if matches!(
            self.log_read_states.get(&source_id),
            Some(LogOpenState::Loading { .. } | LogOpenState::Ready(_))
        ) {
            return;
        }

        let Some(source_node) = self.source_registry.node(source_id).cloned() else {
            self.log_read_states.insert(
                source_id,
                LogOpenState::Failed {
                    message: "未找到来源节点".to_string(),
                },
            );
            return;
        };
        if !source_node.kind.is_log_candidate() {
            self.log_read_states.insert(
                source_id,
                LogOpenState::Failed {
                    message: format!("{} 不是可读取的日志候选", source_node.label),
                },
            );
            return;
        }

        let request = OpenLogRequest {
            location: source_node.location.clone(),
            label: source_node.label.clone(),
            default_encoding: self.selected_encoding.clone(),
        };
        let generation = self.next_log_reader_generation(source_id);
        let task = crate::log_io::log_file_reader::ReaderTask::default();
        let cancelled = task.0.clone();
        let preview = self.source_preview.take();
        let preview_sender = if preview.is_none() {
            let (sender, receiver) = async_channel::bounded(1);
            let preview_cancellation = cancelled.clone();
            cx.spawn(async move |view, cx| {
                if let Ok(prefix) = receiver.recv().await
                    && view
                        .update(cx, |app, cx| {
                            if app.apply_log_preview(source_id, generation, prefix) {
                                cx.notify();
                            }
                        })
                        .is_err()
                {
                    // 窗口已释放，预览和正式结果都不再有消费者。
                    preview_cancellation.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            })
            .detach();
            Some(sender)
        } else {
            None
        };
        self.log_read_states.insert(
            source_id,
            LogOpenState::Loading {
                message: format!("正在读取 {}", source_node.location.display_path()),
                preview,
                _task: task,
            },
        );
        self.placeholder_notice = format!("正在读取 {}", source_node.label);

        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let handle =
                        LogFileReader::open_with_preview(request, &cancelled, preview_sender)?;
                    let viewport = PagedLogViewport::first_page(&handle, source_id, generation)?;
                    Ok((handle, viewport))
                })
                .await;

            view.update(cx, |app, cx| {
                app.apply_log_open_result(source_id, generation, result);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 只接受当前读取任务的首屏，完整结果已经返回时不允许迟到的预览覆盖正文。
    fn apply_log_preview(&mut self, id: SourceId, generation: usize, prefix: LogPreview) -> bool {
        if self.log_reader_generations.get(&id) == Some(&generation)
            && let Some(LogOpenState::Loading { preview, .. }) = self.log_read_states.get_mut(&id)
        {
            *preview = Some(prefix);
            return true;
        }
        false
    }

    /// 应用后台日志读取结果，过期 generation 会被丢弃。
    fn apply_log_open_result(
        &mut self,
        source_id: SourceId,
        generation: usize,
        result: anyhow::Result<(LogReaderHandle, PagedLogViewport)>,
    ) {
        if self.log_reader_generations.get(&source_id).copied() != Some(generation) {
            return;
        }

        match result {
            Ok((handle, viewport)) => {
                if let Some(tab) = self
                    .tabs
                    .iter()
                    .find(|tab| source_id_for_tab_kind(&tab.kind) == Some(source_id))
                    && let Some(state) = self.log_tab_view_states.get_mut(&tab.id)
                {
                    state.paged_viewport = viewport;
                }
                let line_count = handle.line_count();
                let label = handle.label.clone();
                self.log_read_states
                    .insert(source_id, LogOpenState::Ready(handle));
                self.placeholder_notice = format!("已读取 {label}，共 {line_count} 行");
                self.finish_pending_search_activation(source_id);
            }
            Err(error) => {
                self.log_read_states.insert(
                    source_id,
                    LogOpenState::Failed {
                        message: format!("{error:#}"),
                    },
                );
                self.placeholder_notice = format!("日志读取失败：{error:#}");
            }
        }
    }

    /// 展示压缩包密码弹窗，缺少具体容器键或不支持加密算法时退化为普通错误提示。
    fn present_archive_password_prompt(
        &mut self,
        password_error: ArchivePasswordError,
        retry_action: ArchivePasswordRetryAction,
    ) -> bool {
        if password_error.kind == ArchivePasswordErrorKind::Unsupported {
            self.placeholder_notice = password_error.to_string();
            return false;
        }
        let Some(key) = password_error.key.clone() else {
            self.placeholder_notice = password_error.to_string();
            return false;
        };
        if password_error.is_invalid_password() {
            self.archive_passwords.remove(&key);
        }

        let input = TextInputState {
            is_focused: true,
            ..TextInputState::default()
        };
        self.archive_password_prompt = Some(ArchivePasswordPromptState {
            message: password_error
                .is_invalid_password()
                .then(|| "密码错误，请重新输入".to_string()),
            error: password_error,
            input,
            retry_action,
        });
        self.placeholder_notice = "请输入压缩包密码后继续".to_string();
        true
    }

    /// 关闭压缩包密码弹窗，不保存输入内容。
    pub(crate) fn cancel_archive_password_prompt(&mut self) {
        self.archive_password_prompt = None;
        self.placeholder_notice = "已取消压缩包密码输入".to_string();
    }

    /// 提交压缩包密码并重试原始用户动作。
    pub(crate) fn submit_archive_password_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(mut prompt) = self.archive_password_prompt.take() else {
            return;
        };
        let password = prompt.input.value.clone();
        if password.is_empty() {
            prompt.message = Some("请输入压缩包密码".to_string());
            prompt.input.is_focused = true;
            self.archive_password_prompt = Some(prompt);
            return;
        }
        let Some(key) = prompt.error.key.clone() else {
            self.placeholder_notice = prompt.error.to_string();
            return;
        };

        self.archive_passwords.insert(key, password);
        self.placeholder_notice = "已保存本次会话密码，正在重试操作".to_string();
        self.retry_archive_password_action(prompt.retry_action, cx);
    }

    /// 按弹窗记录的用户动作重新执行压缩包解锁追加物化。
    fn retry_archive_password_action(
        &mut self,
        retry_action: ArchivePasswordRetryAction,
        cx: &mut Context<Self>,
    ) {
        match retry_action {
            ArchivePasswordRetryAction::ReloadArchiveNode { source_id } => {
                self.start_archive_node_password_retry(source_id, cx);
            }
        }
    }

    /// 聚焦压缩包密码输入框。
    pub(crate) fn focus_archive_password_input(&mut self) {
        if let Some(prompt) = self.archive_password_prompt.as_mut() {
            prompt.input.is_focused = true;
            prompt.input.marked_range = None;
        }
    }

    /// 返回压缩包密码输入框选区。
    pub(crate) fn archive_password_input_selection_range(&self) -> Option<std::ops::Range<usize>> {
        let prompt = self.archive_password_prompt.as_ref()?;
        input_selection_range(&prompt.input)
    }

    /// 处理压缩包密码输入框键盘操作。
    pub(crate) fn handle_archive_password_key(
        &mut self,
        keystroke: &Keystroke,
        cx: &mut Context<Self>,
    ) {
        match keystroke.key.as_str() {
            "enter" => self.submit_archive_password_prompt(cx),
            "escape" => self.cancel_archive_password_prompt(),
            "backspace" => self.delete_archive_password_backward(),
            "delete" => self.delete_archive_password_forward(),
            "left" => self.move_archive_password_cursor_left(),
            "right" => self.move_archive_password_cursor_right(),
            "home" => self.move_archive_password_cursor_to_start(),
            "end" => self.move_archive_password_cursor_to_end(),
            _ => {
                if let Some(key_char) = keystroke.key_char.as_ref()
                    && !keystroke.modifiers.platform
                    && !key_char.chars().any(char::is_control)
                {
                    self.replace_archive_password_selection(key_char);
                }
            }
        }
    }

    /// 开始密码输入框鼠标选择。
    pub(crate) fn begin_archive_password_pointer_selection(
        &mut self,
        character_index: usize,
        granularity: TextSelectionGranularity,
    ) {
        let Some(prompt) = self.archive_password_prompt.as_mut() else {
            return;
        };
        let text_len = character_count(&prompt.input.value);
        let character_index = character_index.min(text_len);
        let range = match granularity {
            TextSelectionGranularity::Character => character_index..character_index,
            TextSelectionGranularity::Word => word_range_at(&prompt.input.value, character_index)
                .unwrap_or(character_index..character_index),
            TextSelectionGranularity::Line => 0..text_len,
        };
        prompt.input.cursor = range.end;
        prompt.input.selection_anchor = Some(range.start);
        prompt.input.marked_range = None;
        prompt.input.selection_drag = Some(InputTextSelectionDrag {
            anchor_range: range,
            granularity,
        });
        prompt.input.is_focused = true;
    }

    /// 更新密码输入框鼠标拖拽选择。
    pub(crate) fn update_archive_password_pointer_selection(&mut self, character_index: usize) {
        let Some(prompt) = self.archive_password_prompt.as_mut() else {
            return;
        };
        let Some(selection_drag) = prompt.input.selection_drag.clone() else {
            return;
        };
        let text_len = character_count(&prompt.input.value);
        let character_index = character_index.min(text_len);
        let next_range = match selection_drag.granularity {
            TextSelectionGranularity::Character => character_index..character_index,
            TextSelectionGranularity::Word => word_range_at(&prompt.input.value, character_index)
                .unwrap_or(character_index..character_index),
            TextSelectionGranularity::Line => 0..text_len,
        };
        prompt.input.selection_anchor =
            Some(selection_drag.anchor_range.start.min(next_range.start));
        prompt.input.cursor = selection_drag.anchor_range.end.max(next_range.end);
        prompt.input.marked_range = None;
    }

    /// 结束密码输入框鼠标选择。
    pub(crate) fn finish_archive_password_pointer_selection(&mut self) {
        if let Some(prompt) = self.archive_password_prompt.as_mut() {
            prompt.input.selection_drag = None;
        }
    }

    /// 删除密码输入框光标前的字符或当前选区。
    fn delete_archive_password_backward(&mut self) {
        if self.archive_password_input_selection_range().is_some() {
            self.replace_archive_password_selection("");
            return;
        }
        let Some(prompt) = self.archive_password_prompt.as_mut() else {
            return;
        };
        if prompt.input.cursor == 0 {
            return;
        }
        let cursor = prompt.input.cursor;
        prompt.input.value = remove_character_range(&prompt.input.value, cursor - 1..cursor);
        prompt.input.cursor -= 1;
        prompt.input.marked_range = None;
        prompt.message = None;
    }

    /// 删除密码输入框光标后的字符或当前选区。
    fn delete_archive_password_forward(&mut self) {
        if self.archive_password_input_selection_range().is_some() {
            self.replace_archive_password_selection("");
            return;
        }
        let Some(prompt) = self.archive_password_prompt.as_mut() else {
            return;
        };
        let cursor = prompt.input.cursor;
        if cursor >= character_count(&prompt.input.value) {
            return;
        }
        prompt.input.value = remove_character_range(&prompt.input.value, cursor..cursor + 1);
        prompt.input.marked_range = None;
        prompt.message = None;
    }

    /// 左移密码输入框光标。
    fn move_archive_password_cursor_left(&mut self) {
        if let Some(prompt) = self.archive_password_prompt.as_mut() {
            prompt.input.cursor = prompt.input.cursor.saturating_sub(1);
            prompt.input.selection_anchor = None;
            prompt.input.marked_range = None;
        }
    }

    /// 右移密码输入框光标。
    fn move_archive_password_cursor_right(&mut self) {
        if let Some(prompt) = self.archive_password_prompt.as_mut() {
            prompt.input.cursor =
                (prompt.input.cursor + 1).min(character_count(&prompt.input.value));
            prompt.input.selection_anchor = None;
            prompt.input.marked_range = None;
        }
    }

    /// 将密码输入框光标移动到开头。
    fn move_archive_password_cursor_to_start(&mut self) {
        if let Some(prompt) = self.archive_password_prompt.as_mut() {
            prompt.input.cursor = 0;
            prompt.input.selection_anchor = None;
            prompt.input.marked_range = None;
        }
    }

    /// 将密码输入框光标移动到末尾。
    fn move_archive_password_cursor_to_end(&mut self) {
        if let Some(prompt) = self.archive_password_prompt.as_mut() {
            prompt.input.cursor = character_count(&prompt.input.value);
            prompt.input.selection_anchor = None;
            prompt.input.marked_range = None;
        }
    }

    /// 替换密码输入框选区或在光标处插入文本。
    fn replace_archive_password_selection(&mut self, replacement: &str) {
        let Some(prompt) = self.archive_password_prompt.as_mut() else {
            return;
        };
        let selection_range = input_selection_range(&prompt.input)
            .unwrap_or(prompt.input.cursor..prompt.input.cursor);
        let mut next_text = remove_character_range(&prompt.input.value, selection_range.clone());
        next_text = insert_text_at_character_index(&next_text, selection_range.start, replacement);
        prompt.input.value = next_text;
        prompt.input.cursor = selection_range.start + character_count(replacement);
        prompt.input.selection_anchor = None;
        prompt.input.marked_range = None;
        prompt.message = None;
    }

    /// 为指定日志来源生成下一次读取 generation。
    fn next_log_reader_generation(&mut self, source_id: SourceId) -> usize {
        self.log_reader_generation_counter = self
            .log_reader_generation_counter
            .checked_add(1)
            .expect("日志读取任务序号已耗尽");
        self.log_reader_generations
            .insert(source_id, self.log_reader_generation_counter);
        self.log_reader_generation_counter
    }

    /// 释放某个标签页对应的运行期资源，避免关闭 tab 后继续占用内存。
    fn release_resources_for_tab_kind(&mut self, kind: &TabKind) {
        match kind {
            TabKind::LogSource { source_id, .. } => {
                self.log_read_states.remove(source_id);
                self.log_reader_generations.remove(source_id);
            }
            TabKind::JstackAnalysis { analysis_id } => {
                self.jstack_analyses.remove(analysis_id);
            }
            TabKind::RuntimeAnalysis { analysis_id } => {
                self.runtime_analyses.remove(analysis_id);
            }
            TabKind::SshTerminal { session_id } => {
                self.disconnect_terminal_session(*session_id);
            }
            TabKind::RemoteFileManager { session_id } => {
                self.disconnect_remote_file_session(*session_id);
            }
            TabKind::RdpSession { session_id } => {
                self.disconnect_rdp_session(*session_id);
            }
            TabKind::Assistant { session_id } => {
                // 实体 Drop 会取消仍在运行的模型/工具任务。
                self.assistant_tabs.remove(session_id);
            }
            TabKind::Empty => {}
        }
    }

    /// 只保留指定来源的日志读取状态；非日志 tab 会清空全部读取结果。
    fn retain_reader_for_source(&mut self, kept_source_id: Option<SourceId>) {
        match kept_source_id {
            Some(source_id) => {
                self.log_read_states.retain(|id, _| *id == source_id);
                self.log_reader_generations.retain(|id, _| *id == source_id);
            }
            None => {
                self.log_read_states.clear();
                self.log_reader_generations.clear();
            }
        }
    }

    /// 只保留指定 Jstack 分析 tab 的结果；非分析 tab 会清空全部分析状态。
    fn retain_jstack_analysis_for_tab_kind(&mut self, kept_kind: &TabKind) {
        match kept_kind {
            TabKind::JstackAnalysis { analysis_id } => {
                self.jstack_analyses
                    .retain(|existing_id, _| *existing_id == *analysis_id);
            }
            TabKind::Empty
            | TabKind::LogSource { .. }
            | TabKind::SshTerminal { .. }
            | TabKind::RemoteFileManager { .. }
            | TabKind::RdpSession { .. }
            | TabKind::RuntimeAnalysis { .. }
            | TabKind::Assistant { .. } => {
                self.jstack_analyses.clear();
            }
        }
    }

    /// 只保留指定 Runtime 分析 tab 的结果；非 Runtime 分析 tab 会清空全部 Runtime 状态。
    fn retain_runtime_analysis_for_tab_kind(&mut self, kept_kind: &TabKind) {
        match kept_kind {
            TabKind::RuntimeAnalysis { analysis_id } => {
                self.runtime_analyses
                    .retain(|existing_id, _| *existing_id == *analysis_id);
            }
            TabKind::Empty
            | TabKind::LogSource { .. }
            | TabKind::JstackAnalysis { .. }
            | TabKind::SshTerminal { .. }
            | TabKind::RemoteFileManager { .. }
            | TabKind::RdpSession { .. }
            | TabKind::Assistant { .. } => {
                self.runtime_analyses.clear();
            }
        }
    }

    /// 只保留指定 SSH 终端 tab 的会话；非终端 tab 会断开全部终端。
    fn retain_terminal_session_for_tab_kind(&mut self, kept_kind: &TabKind) {
        let kept_session_id = match kept_kind {
            TabKind::SshTerminal { session_id } => Some(*session_id),
            TabKind::Empty
            | TabKind::LogSource { .. }
            | TabKind::JstackAnalysis { .. }
            | TabKind::RemoteFileManager { .. }
            | TabKind::RdpSession { .. }
            | TabKind::RuntimeAnalysis { .. }
            | TabKind::Assistant { .. } => None,
        };
        let sessions_to_disconnect = self
            .terminal_sessions
            .keys()
            .copied()
            .filter(|session_id| Some(*session_id) != kept_session_id)
            .collect::<Vec<_>>();
        for session_id in sessions_to_disconnect {
            self.disconnect_terminal_session(session_id);
        }
    }

    /// 只保留指定远程文件管理 tab 的会话；非远程文件 tab 会断开全部文件管理会话。
    fn retain_remote_file_session_for_tab_kind(&mut self, kept_kind: &TabKind) {
        let kept_session_id = match kept_kind {
            TabKind::RemoteFileManager { session_id } => Some(*session_id),
            TabKind::Empty
            | TabKind::LogSource { .. }
            | TabKind::JstackAnalysis { .. }
            | TabKind::RuntimeAnalysis { .. }
            | TabKind::SshTerminal { .. }
            | TabKind::RdpSession { .. }
            | TabKind::Assistant { .. } => None,
        };
        let sessions_to_disconnect = self
            .remote_file_sessions
            .keys()
            .copied()
            .filter(|session_id| Some(*session_id) != kept_session_id)
            .collect::<Vec<_>>();
        for session_id in sessions_to_disconnect {
            self.disconnect_remote_file_session(session_id);
        }
    }

    /// 只保留指定智能助手 tab 的独立会话；非助手 tab 会丢弃全部助手实体。
    fn retain_assistant_tab_for_tab_kind(&mut self, kept_kind: &TabKind) {
        let kept_session_id = match kept_kind {
            TabKind::Assistant { session_id } => Some(*session_id),
            TabKind::Empty
            | TabKind::LogSource { .. }
            | TabKind::JstackAnalysis { .. }
            | TabKind::RuntimeAnalysis { .. }
            | TabKind::SshTerminal { .. }
            | TabKind::RemoteFileManager { .. }
            | TabKind::RdpSession { .. } => None,
        };
        if let Some(session_id) = kept_session_id {
            self.assistant_tabs.retain(|id, _| *id == session_id);
        } else {
            self.assistant_tabs.clear();
        }
    }

    /// 返回指定来源的日志读取状态。
    pub(crate) fn log_read_state(&self, source_id: SourceId) -> Option<&LogOpenState> {
        self.log_read_states.get(&source_id)
    }

    /// 返回当前激活日志标签页的读取句柄。
    pub(crate) fn active_log_handle(&self) -> Option<&LogReaderHandle> {
        let TabKind::LogSource { source_id, .. } = self.active_tab_kind() else {
            return None;
        };

        match self.log_read_state(source_id)? {
            LogOpenState::Ready(handle) => Some(handle),
            LogOpenState::Idle | LogOpenState::Loading { .. } | LogOpenState::Failed { .. } => None,
        }
    }

    /// 确保指定 tab 拥有日志阅读区视图状态。
    pub(crate) fn ensure_log_tab_view_state(&mut self, tab_id: usize) {
        self.log_tab_view_states.entry(tab_id).or_default();
    }

    /// 返回指定 tab 的阅读区视图状态。
    pub(crate) fn log_tab_view_state(&self, tab_id: usize) -> Option<&LogTabViewState> {
        self.log_tab_view_states.get(&tab_id)
    }

    /// 返回指定 tab 的可变阅读区视图状态。
    pub(crate) fn log_tab_view_state_mut(&mut self, tab_id: usize) -> Option<&mut LogTabViewState> {
        self.log_tab_view_states.get_mut(&tab_id)
    }

    /// 为指定标签登记行列视口。渲染线程只取已交付的窗口，缺失区域交给后台读取。
    pub(crate) fn request_paged_log_prefetch(
        &mut self,
        tab_id: usize,
        handle: &LogReaderHandle,
        visible: PagedLogPrefetchRequest,
        cx: &mut Context<Self>,
    ) {
        let _span = PerfSpan::new("request_paged_log_prefetch");
        let crate::log_io::log_file_reader::LogDocument::Paged(document) = handle.document() else {
            return;
        };
        let Some(state) = self.log_tab_view_states.get_mut(&tab_id) else {
            return;
        };
        // 关闭其他标签或切换窗口也会清理拖动状态，不能让旧手势继续接收中间帧。
        if self
            .log_scrollbar_drag
            .is_none_or(|drag| drag.tab_id != tab_id)
        {
            state.paged_viewport.end_drag();
        }
        let Some(request) = state.paged_viewport.request(visible, document.line_count()) else {
            return;
        };
        let document = document.clone();
        let rows = request.rows.clone();
        let columns = request.columns.clone();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { document.viewport(rows, columns) })
                .await;

            // 标签页关闭后状态随之释放，迟到的窗口不能写入新标签。
            view.update(cx, |app, cx| {
                if let Some(state) = app.log_tab_view_states.get_mut(&tab_id) {
                    state.paged_viewport.finish(&request, result);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// 为分页日志可见文本安排后台语法高亮预取；UI 首帧只显示已有高亮缓存。
    ///
    /// 参数说明：
    /// - `tab_id`：当前日志标签页 ID。
    /// - `source_id`：日志来源节点 ID。
    /// - `language`：当前日志识别出的语法高亮语言。
    /// - `lines`：需要补算高亮的可见文本切片。
    /// - `cx`：应用上下文，用于调度后台高亮并通知 UI 刷新。
    pub(crate) fn request_log_highlight_prefetch(
        &mut self,
        tab_id: usize,
        source_id: SourceId,
        language: HighlightLanguage,
        lines: Vec<(usize, String)>,
        cx: &mut Context<Self>,
    ) {
        if lines.is_empty() || language == HighlightLanguage::Plain {
            return;
        }

        let Some(first_line) = lines.first().map(|(line_number, _)| *line_number) else {
            return;
        };
        let Some(last_line) = lines.last().map(|(line_number, _)| *line_number) else {
            return;
        };
        let request = LogHighlightPrefetchRequest {
            source_id,
            language,
            start_line: first_line,
            max_lines: last_line.saturating_sub(first_line).saturating_add(1),
        };

        let Some(state) = self.log_tab_view_states.get_mut(&tab_id) else {
            return;
        };
        let requested_end = request.start_line.saturating_add(request.max_lines);
        if state
            .pending_highlight_prefetch
            .as_ref()
            .is_some_and(|pending| {
                pending.source_id == request.source_id
                    && pending.language == request.language
                    && pending.start_line <= request.start_line
                    && pending.start_line.saturating_add(pending.max_lines) >= requested_end
            })
        {
            return;
        }

        state.pending_highlight_prefetch = Some(request.clone());
        let highlight_cache = state.highlight_cache.clone();

        cx.spawn(async move |view, cx| {
            cx.background_executor()
                .spawn(async move {
                    for (line_number, text) in lines {
                        highlight_cache.highlight_line(line_number, language, &text);
                    }
                })
                .await;

            view.update(cx, |app, cx| {
                if let Some(state) = app.log_tab_view_states.get_mut(&tab_id)
                    && state
                        .pending_highlight_prefetch
                        .as_ref()
                        .is_some_and(|pending| pending == &request)
                {
                    state.pending_highlight_prefetch = None;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 切换到指定标签页。
    pub(crate) fn activate_tab(&mut self, tab_id: usize) {
        let _span = PerfSpan::new("activate_tab");
        if self.active_tab_id == Some(tab_id) {
            return;
        }
        if self.tabs.iter().any(|tab| tab.id == tab_id) {
            // 切换标签前释放 RDP 已按下按键，避免远端按键状态跨标签残留。
            self.release_rdp_input();
            self.active_tab_id = Some(tab_id);
            self.close_log_search_results_for_active_non_log_tab();
            self.sync_source_tree_selection_from_active_tab();
            self.placeholder_notice = format!("已切换到 {}", self.active_tab_title());
        }
    }

    /// 进入非日志标签时关闭仍在展示的日志搜索结果面板。
    ///
    /// 说明：结果面板由搜索活动状态、当前工作区、当前标签是否为日志页以及该日志是否在
    /// 搜索范围内共同决定是否可见，并没有独立的打开标志；这里只在仍有搜索活动且当前标签不是日志页时
    /// 复用完整关闭流程，以同步取消搜索任务、清理结果和正文命中高亮，同时保留搜索对话框
    /// 中的查询条件。切换到搜索范围外的日志页时只隐藏面板，切回后仍可继续查看结果。
    fn close_log_search_results_for_active_non_log_tab(&mut self) {
        let is_non_log_tab = matches!(
            self.active_tab_kind(),
            TabKind::JstackAnalysis { .. }
                | TabKind::RuntimeAnalysis { .. }
                | TabKind::RdpSession { .. }
                | TabKind::Assistant { .. }
        );
        if is_non_log_tab && self.has_log_search_activity() {
            self.close_log_search_results_panel();
        }
    }

    /// 在 UI 事件中切换标签页，并同步清理 Jstack 方块悬浮气泡。
    pub(crate) fn activate_tab_with_context(&mut self, tab_id: usize, _cx: &mut Context<Self>) {
        self.clear_jstack_cell_hover_preview();
        self.activate_tab(tab_id);
    }

    /// 让来源树视觉选中跟随当前日志标签，并确保当前文件所在目录可见。
    ///
    /// 说明：这里是 UI 视图同步，不触发日志读取或目录懒加载；普通 tab 切换不是主动多选。
    /// 若用户已经主动多选多个搜索文件，仅更新强激活态，避免悄悄改写搜索范围。
    fn sync_source_tree_selection_from_active_tab(&mut self) {
        let TabKind::LogSource { source_id, .. } = self.active_tab_kind() else {
            return;
        };

        let was_selected = self.source_registry.selected_id() == Some(source_id);
        let expanded = self.source_registry.expand_ancestors(source_id);
        let selected = if was_selected {
            true
        } else {
            self.source_registry.select(source_id).is_some()
        };
        if selected {
            if self.selected_search_source_ids.len() <= 1 {
                self.selected_search_source_ids.clear();
                self.selected_search_source_ids.insert(source_id);
                self.last_source_selection_anchor = Some(source_id);
            }
            if !was_selected || expanded {
                self.scroll_source_into_view(source_id);
            }
        }
    }

    pub(crate) fn set_hovered_tab(&mut self, tab_id: usize, is_hovered: bool) -> bool {
        if is_hovered {
            if self.hovered_tab_id == Some(tab_id) {
                return false;
            }
            self.hovered_tab_id = Some(tab_id);
            true
        } else if self.hovered_tab_id == Some(tab_id) {
            self.hovered_tab_id = None;
            true
        } else {
            false
        }
    }

    /// 关闭指定标签页；最后一个标签关闭后不再保留占位标签。
    pub(crate) fn close_tab(&mut self, tab_id: usize) {
        self.close_active_menu();

        let closed_index = self
            .tabs
            .iter()
            .position(|tab| tab.id == tab_id)
            .unwrap_or(0);
        let closed_tab_kind = self
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .map(|tab| tab.kind.clone());
        self.tabs.retain(|tab| tab.id != tab_id);
        self.log_tab_view_states.remove(&tab_id);
        if let Some(kind) = closed_tab_kind {
            self.release_resources_for_tab_kind(&kind);
        }
        if self.hovered_tab_id == Some(tab_id) {
            self.hovered_tab_id = None;
        }
        if self
            .log_scrollbar_drag
            .is_some_and(|drag| drag.tab_id == tab_id)
        {
            self.log_scrollbar_drag = None;
        }
        if self.active_tab_id == Some(tab_id) {
            // 优先接替右侧邻居，没有右侧邻居时回退到左侧最后一个；没有剩余标签则为 None。
            self.active_tab_id = self
                .tabs
                .get(closed_index.min(self.tabs.len().saturating_sub(1)))
                .map(|tab| tab.id);
            self.close_log_search_results_for_active_non_log_tab();
            self.sync_source_tree_selection_from_active_tab();
        }
        if self.tabs.is_empty() {
            self.reset_log_text_selection();
            self.log_scrollbar_drag = None;
            self.reset_log_search_runtime_state();
            self.sync_source_panel_welcome_state();
            self.placeholder_notice = "已关闭最后一个标签".to_string();
            return;
        }
        self.placeholder_notice = "已关闭标签页".to_string();
    }

    /// 在 UI 事件中关闭指定标签页，并同步清理 Jstack 方块悬浮气泡。
    pub(crate) fn close_tab_with_context(&mut self, tab_id: usize, _cx: &mut Context<Self>) {
        self.clear_jstack_cell_hover_preview();
        self.close_tab(tab_id);
    }

    /// 关闭指定标签之外的其他标签，并激活保留标签。
    pub(crate) fn close_other_tabs(&mut self, tab_id: usize) {
        let Some(kept_tab) = self.tabs.iter().find(|tab| tab.id == tab_id).cloned() else {
            self.placeholder_notice = "未找到需要保留的标签页".to_string();
            return;
        };

        let removed_count = self.tabs.len().saturating_sub(1);
        let kept_source_id = source_id_for_tab_kind(&kept_tab.kind);
        let kept_kind = kept_tab.kind.clone();
        self.tabs = vec![kept_tab];
        self.log_tab_view_states
            .retain(|existing_tab_id, _| *existing_tab_id == tab_id);
        self.ensure_log_tab_view_state(tab_id);
        self.retain_reader_for_source(kept_source_id);
        self.retain_jstack_analysis_for_tab_kind(&kept_kind);
        self.retain_runtime_analysis_for_tab_kind(&kept_kind);
        self.retain_terminal_session_for_tab_kind(&kept_kind);
        self.retain_remote_file_session_for_tab_kind(&kept_kind);
        self.retain_rdp_session_for_tab_kind(&kept_kind);
        self.retain_assistant_tab_for_tab_kind(&kept_kind);
        self.active_tab_id = Some(tab_id);
        self.close_log_search_results_for_active_non_log_tab();
        self.sync_source_tree_selection_from_active_tab();
        self.hovered_tab_id = None;
        self.log_scrollbar_drag = None;
        self.placeholder_notice = if removed_count == 0 {
            "没有其他标签可关闭".to_string()
        } else {
            format!("已关闭 {removed_count} 个其他标签")
        };
    }

    /// 在 UI 事件中关闭其他标签页，并同步清理 Jstack 方块悬浮气泡。
    pub(crate) fn close_other_tabs_with_context(&mut self, tab_id: usize, _cx: &mut Context<Self>) {
        self.clear_jstack_cell_hover_preview();
        self.close_other_tabs(tab_id);
    }

    /// 关闭全部标签；关闭后不再保留占位标签。
    pub(crate) fn close_all_tabs(&mut self) {
        self.tabs.clear();
        self.log_read_states.clear();
        self.log_reader_generations.clear();
        self.log_tab_view_states.clear();
        self.jstack_analyses.clear();
        self.runtime_analyses.clear();
        self.disconnect_all_terminal_sessions();
        self.disconnect_all_remote_file_sessions();
        self.disconnect_all_rdp_sessions();
        self.assistant_tabs.clear();
        self.active_tab_id = None;
        self.hovered_tab_id = None;
        self.reset_log_text_selection();
        self.log_scrollbar_drag = None;
        self.reset_log_search_runtime_state();
        self.sync_source_panel_welcome_state();
        self.placeholder_notice = "已关闭全部标签".to_string();
    }

    /// 在 UI 事件中关闭全部标签页，并同步清理 Jstack 方块悬浮气泡。
    pub(crate) fn close_all_tabs_with_context(&mut self, _cx: &mut Context<Self>) {
        self.clear_jstack_cell_hover_preview();
        self.close_all_tabs();
    }

    /// 主窗口关闭前取消所有后台工作并释放目录租约；旧加载结果不得重建已关闭的工作区。
    pub(crate) fn prepare_to_close(&mut self) {
        if let Some(cancellation) = self.source_load_cancellation.take() {
            cancellation.cancel();
        }
        self.source_load_generation = self
            .source_load_generation
            .checked_add(1)
            .expect("来源加载任务序号已耗尽");
        for (_, cancellation) in self.archive_retry_cancellations.drain() {
            cancellation.cancel();
        }
        self.close_all_tabs();
        self.source_workspace_lease = None;
        if let Some(root) = self.source_workspace_root.take() {
            crate::loader::workspace::delete_workspace_best_effort(root);
        }
    }

    pub(crate) fn active_tab(&self) -> Option<&ArgusTab> {
        let active_tab_id = self.active_tab_id?;
        self.tabs.iter().find(|tab| tab.id == active_tab_id)
    }

    /// 返回当前激活标签类型；缺失时按空标签兜底。
    pub(crate) fn active_tab_kind(&self) -> TabKind {
        self.active_tab()
            .map(|tab| tab.kind.clone())
            .unwrap_or(TabKind::Empty)
    }

    /// 请求来源树滚动到指定可见节点。
    pub(crate) fn scroll_source_into_view(&mut self, source_id: SourceId) {
        let index = if self.is_source_tree_filtering() {
            self.filtered_source_ids
                .iter()
                .position(|visible_id| *visible_id == source_id)
        } else {
            self.source_registry.visible_index_of(source_id)
        };

        if let Some(index) = index {
            self.source_tree_scroll
                .scroll_to_item(index, ScrollStrategy::Center);
        }
    }

    /// 在主窗口渲染前保留主题同步入口；当前仅支持暗色主题，因此不随系统外观切换。
    pub(crate) fn sync_window_appearance_theme(&mut self, _window: &Window) {}

    /// 返回设置下拉框中的主题选项。
    pub(crate) fn theme_options(&self) -> Vec<ThemeOption> {
        self.theme_manager.theme_options()
    }

    /// 返回当前主题在下拉框中的展示文案。
    pub(crate) fn selected_theme_label(&self) -> String {
        self.theme_manager
            .label_for_theme_id(&self.selected_theme_id)
    }

    /// 切换设置模态框中的主题下拉框展开状态。
    pub(crate) fn toggle_theme_dropdown(&mut self) {
        if self.is_theme_dropdown_open {
            self.close_theme_dropdown();
            return;
        }

        self.is_theme_dropdown_open = true;
    }

    /// 关闭设置模态框中的主题下拉框。
    pub(crate) fn close_theme_dropdown(&mut self) {
        self.is_theme_dropdown_open = false;
    }

    /// 按主题 TOML 文件名选择主题，并立即持久化设置。
    pub(crate) fn select_theme(&mut self, theme_id: String) {
        let resolved_theme_id = self.theme_manager.resolve_theme_id(&theme_id);
        self.selected_theme_id = resolved_theme_id.clone();
        self.theme = self.theme_manager.theme_for_id(&resolved_theme_id);
        self.config.appearance.theme_mode = resolved_theme_id.clone();
        self.is_theme_dropdown_open = false;
        self.placeholder_notice = format!("主题已切换为 {resolved_theme_id}");
        self.persist_config_or_report();
    }

    /// 调整日志内容字号，并限制在外观设置允许的可读范围内。
    pub(crate) fn adjust_log_content_font_size(&mut self, delta: f32) {
        self.log_content_font_size = (self.log_content_font_size + delta)
            .clamp(LOG_CONTENT_FONT_SIZE_MIN, LOG_CONTENT_FONT_SIZE_MAX);
        self.config.appearance.log_content_font_size = self.log_content_font_size;
        self.placeholder_notice =
            format!("日志内容字号已调整为 {:.0}px", self.log_content_font_size);
        self.persist_config_or_report();
    }

    pub(crate) fn adjust_max_archive_depth(&mut self, delta: isize) {
        self.config.loader.max_archive_depth = self
            .config
            .loader
            .max_archive_depth
            .saturating_add_signed(delta)
            .clamp(0, 8);
        self.placeholder_notice = format!(
            "嵌套压缩包深度已调整为 {} 层",
            self.config.loader.max_archive_depth
        );
        self.persist_config_or_report();
    }

    /// 把最大日志大小翻到上一档（2 倍），范围收敛到配置上下限。
    pub(crate) fn increase_max_log_size(&mut self) {
        let current = normalize_max_log_size_mb(self.config.loader.max_log_size_mb);
        self.set_max_log_size(current.saturating_mul(2));
    }

    /// 把最大日志大小降到下一档（1/2），范围收敛到配置上下限。
    pub(crate) fn decrease_max_log_size(&mut self) {
        let current = normalize_max_log_size_mb(self.config.loader.max_log_size_mb);
        self.set_max_log_size(current / 2);
    }

    /// 写入最大日志大小并持久化配置。
    fn set_max_log_size(&mut self, max_log_size_mb: u64) {
        let next = max_log_size_mb.clamp(MAX_LOG_SIZE_MB_MIN, MAX_LOG_SIZE_MB_MAX);
        self.config.loader.max_log_size_mb = next;
        self.placeholder_notice = format!(
            "最大日志大小已调整为 {}",
            crate::utils::size_format::format_bytes(next.saturating_mul(1024 * 1024))
        );
        self.persist_config_or_report();
    }

    /// 切换符号链接跟随策略，设置会影响后续目录来源加载任务。
    pub(crate) fn toggle_follow_symlinks(&mut self) {
        self.config.loader.follow_symlinks = !self.config.loader.follow_symlinks;
        self.placeholder_notice = if self.config.loader.follow_symlinks {
            "日志加载已允许跟随符号链接".to_string()
        } else {
            "日志加载已禁止跟随符号链接".to_string()
        };
        self.persist_config_or_report();
    }

    /// 切换「Option 键作为 Meta」终端输入设置；保存后下一次按键生效。
    pub(crate) fn toggle_terminal_option_as_meta(&mut self) {
        self.config.terminal.option_as_meta = !self.config.terminal.option_as_meta;
        self.placeholder_notice = if self.config.terminal.option_as_meta {
            "已开启 Option 键作为 Meta".to_string()
        } else {
            "已关闭 Option 键作为 Meta".to_string()
        };
        self.persist_config_or_report();
    }

    /// 切换一个 Skill 的启用状态；保存后下一轮会话生效。
    pub(crate) fn toggle_skill_enabled(&mut self, name: &str) {
        let disabled = &mut self.config.ai.disabled_skills;
        let (message, notice) =
            if let Some(position) = disabled.iter().position(|entry| entry == name) {
                disabled.remove(position);
                (
                    format!("Skill“{name}”已启用，下一轮会话生效"),
                    format!("Skill“{name}”已启用"),
                )
            } else {
                disabled.push(name.to_string());
                (
                    format!("Skill“{name}”已禁用，下一轮会话生效"),
                    format!("Skill“{name}”已禁用"),
                )
            };
        self.skill_management_message = Some(SkillManagementMessage::success(message));
        self.placeholder_notice = notice;
        self.config.ai.normalize();
        self.persist_config_or_report();
    }

    /// 删除一个已导入的 Skill；同时清理禁用列表残留。
    pub(crate) fn delete_skill(&mut self, name: &str) {
        let config_root = self.skill_config_root();
        let outcome = match crate::agent::skills::remove_imported_skill(name, &config_root) {
            Ok(true) => {
                let disabled = &mut self.config.ai.disabled_skills;
                if let Some(position) = disabled.iter().position(|entry| entry == name) {
                    disabled.remove(position);
                    self.config.ai.normalize();
                    self.persist_config_or_report();
                }
                Ok(format!("已删除 Skill“{name}”"))
            }
            Ok(false) => Err(format!("Skill“{name}”不存在")),
            Err(error) => Err(format!("删除 Skill 失败：{error}")),
        };
        self.apply_skill_management_message(outcome);
    }

    /// 打开系统路径选择对话框导入 Skill；可选目录或 .zip 文件。
    pub(crate) fn open_skill_import_picker(&mut self, cx: &mut Context<Self>) {
        let app_context: &gpui::App = (*cx).borrow();
        let receiver = app_context.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: true,
            multiple: false,
            prompt: Some(gpui::SharedString::from(
                "选择要导入的 Skill 目录或 .zip 文件",
            )),
        });
        cx.spawn(async move |view, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await
                && let Some(path) = paths.first()
            {
                let _ = view.update(cx, |app, cx| {
                    app.import_selected_skill(path.clone());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 校验并导入用户选择的 Skill 来源。
    fn import_selected_skill(&mut self, path: std::path::PathBuf) {
        if path.is_file()
            && !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
        {
            self.apply_skill_management_message(Err(
                "导入文件必须是 .zip 或包含 SKILL.md 的目录".to_string()
            ));
            return;
        }
        let config_root = self.skill_config_root();
        let outcome = crate::agent::skills::import_skill_from_path(&path, &config_root)
            .map(|name| format!("已导入 Skill“{name}”，下一轮会话生效"));
        self.apply_skill_management_message(outcome);
    }

    /// 把 Skill 管理操作结果同时写入分区内反馈和主窗口状态栏。
    fn apply_skill_management_message(&mut self, outcome: Result<String, String>) {
        let message = match outcome {
            Ok(text) => SkillManagementMessage::success(text),
            Err(text) => SkillManagementMessage::failure(text),
        };
        self.placeholder_notice = message.text.clone();
        self.skill_management_message = Some(message);
    }

    /// 返回 Skill 导入目录所在的配置根（settings.toml 所在目录）。
    fn skill_config_root(&self) -> std::path::PathBuf {
        self.config_manager
            .settings_path()
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    }
}

/// 从标签类型中提取日志来源 ID；非日志标签返回 `None`。
fn source_id_for_tab_kind(kind: &TabKind) -> Option<SourceId> {
    match kind {
        TabKind::LogSource { source_id, .. } => Some(*source_id),
        TabKind::Empty
        | TabKind::JstackAnalysis { .. }
        | TabKind::RuntimeAnalysis { .. }
        | TabKind::SshTerminal { .. }
        | TabKind::RemoteFileManager { .. }
        | TabKind::RdpSession { .. }
        | TabKind::Assistant { .. } => None,
    }
}

/// 返回 Runtime 总览排序字段的默认方向。
fn default_runtime_summary_sort_direction(sort_key: RuntimeSummarySortKey) -> RuntimeSortDirection {
    match sort_key {
        RuntimeSummarySortKey::RequestPath => RuntimeSortDirection::Ascending,
        RuntimeSummarySortKey::RequestCount
        | RuntimeSummarySortKey::AverageDuration
        | RuntimeSummarySortKey::SlowSqlRatio => RuntimeSortDirection::Descending,
    }
}

/// 返回 Runtime 请求明细排序字段的默认方向。
fn default_runtime_request_sort_direction(sort_key: RuntimeRequestSortKey) -> RuntimeSortDirection {
    match sort_key {
        RuntimeRequestSortKey::Username | RuntimeRequestSortKey::RequestPath => {
            RuntimeSortDirection::Ascending
        }
        RuntimeRequestSortKey::RequestTime | RuntimeRequestSortKey::RequestDuration => {
            RuntimeSortDirection::Descending
        }
    }
}

/// 返回 Runtime SQL 明细排序字段的默认方向。
fn default_runtime_sql_sort_direction(sort_key: RuntimeSqlSortKey) -> RuntimeSortDirection {
    match sort_key {
        RuntimeSqlSortKey::SqlText => RuntimeSortDirection::Ascending,
        RuntimeSqlSortKey::ExecuteDuration
        | RuntimeSqlSortKey::AcquireConnectionDuration
        | RuntimeSqlSortKey::CommitDuration
        | RuntimeSqlSortKey::ReleaseConnectionDuration
        | RuntimeSqlSortKey::ParseResultDuration => RuntimeSortDirection::Descending,
    }
}

impl Default for ArgusApp {
    /// 构造默认应用状态，保持与显式 `new` 入口完全一致。
    fn default() -> Self {
        Self::new()
    }
}

impl Render for ArgusApp {
    /// 渲染 Argus 主界面，所有真实业务能力均保持占位。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        main_window::render(self, window, cx)
    }
}

#[cfg(test)]
mod tests;
