//! 文件职责：实现 Jstack 线程日志解析、聚合和读取入口。
//! 创建日期：2026-06-16
//! 修改日期：2026-09-24
//! 作者：Argus 开发团队
//! 主要功能：把多个线程栈日志快照聚合为线程频率矩阵，供主内容区分析页签渲染。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::Result;

use crate::config::{JstackThreadFilterRule, JstackThreadFilterRuleKind, LoaderConfig};
use crate::loader::{SourceId, SourceLocation};
use crate::log_io::log_file_reader::{LogDocument, LogFileReader, OpenLogRequest};

use super::source_input::collect_analysis_files;

/// Jstack 目录递归时识别的普通文本日志扩展名。
const JSTACK_TEXT_EXTENSIONS: &[&str] = &["log", "txt", "out", "dump"];

/// Jstack 线程状态，聚合 UI 会按该枚举映射颜色。
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum JstackThreadState {
    /// Java 线程正在运行或可运行。
    Runnable,
    /// Java 线程阻塞在监视器或锁上。
    Blocked,
    /// Java 线程无限期等待。
    Waiting,
    /// Java 线程限时等待。
    TimedWaiting,
    /// 未识别或缺失状态。
    Other,
}

impl JstackThreadState {
    /// 返回 UI 展示用状态标签。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Runnable => "RUNNABLE",
            Self::Blocked => "BLOCKED",
            Self::Waiting => "WAITING",
            Self::TimedWaiting => "TIMED_WAITING",
            Self::Other => "OTHER",
        }
    }

    /// 解析 `java.lang.Thread.State:` 后面的状态值。
    fn from_state_text(text: &str) -> Self {
        let state = text
            .trim()
            .split(|character: char| character.is_ascii_whitespace() || character == '(')
            .next()
            .unwrap_or_default();
        match state {
            "RUNNABLE" => Self::Runnable,
            "BLOCKED" => Self::Blocked,
            "WAITING" => Self::Waiting,
            "TIMED_WAITING" => Self::TimedWaiting,
            _ => Self::Other,
        }
    }

    /// 返回平票时的状态优先级；数字越小越优先。
    fn tie_break_priority(self) -> usize {
        match self {
            Self::Blocked => 0,
            Self::Runnable => 1,
            Self::TimedWaiting => 2,
            Self::Waiting => 3,
            Self::Other => 4,
        }
    }
}

/// 单个快照中的线程样本。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackThreadSample {
    /// 线程名称，取自 jstack 线程头第一段双引号内容。
    pub thread_name: String,
    /// 规范化线程 ID：优先 Java ID（#id / id=），其次 tid、nid；无法识别时为空。
    pub thread_id: String,
    /// 解析出的线程状态。
    pub state: JstackThreadState,
    /// 当前线程块的完整堆栈行，包含线程头、状态行和后续 `at ...` 明细。
    pub stack_lines: Arc<[String]>,
}

/// 线程在某个快照中的一次具体出现记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackThreadStackOccurrence {
    /// 快照序号，和 `JstackAnalysisResult.snapshots` 对齐。
    pub snapshot_index: usize,
    /// 快照展示名称。
    pub snapshot_label: String,
    /// 快照路径或压缩包虚拟路径。
    pub snapshot_path: String,
    /// 线程名称。
    pub thread_name: String,
    /// 规范化线程 ID，和线程名共同构成线程身份；缺失时使用当前样本的唯一标识。
    pub thread_id: String,
    /// 该次出现解析出的状态。
    pub state: JstackThreadState,
    /// 同一线程身份在同一快照内的出现序号，从 1 开始。
    pub occurrence_index: usize,
    /// 当前线程块完整堆栈行。
    pub stack_lines: Arc<[String]>,
    /// 当前线程块用于过滤匹配的归一化文本，避免 UI 渲染期反复拼接和小写化堆栈。
    pub normalized_stack_text: Arc<str>,
}

/// 线程详情窗口所需的数据快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackThreadDetail {
    /// 被查看的线程名称。
    pub thread_name: String,
    /// 被查看线程的规范化 ID 或缺失 ID 的样本标识。
    pub thread_id: String,
    /// 该线程跨多个快照的出现记录，保持快照输入顺序。
    pub occurrences: Vec<JstackThreadStackOccurrence>,
}

/// 一个被分析文件对应的 Jstack 快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackSnapshot {
    /// 来源树节点 ID。
    pub source_id: SourceId,
    /// 来源展示名称。
    pub label: String,
    /// 来源路径或压缩包虚拟路径。
    pub path: String,
    /// 该快照中解析到的线程样本。
    pub samples: Vec<JstackThreadSample>,
}

/// 分析任务输入目标。
#[derive(Clone, Debug)]
pub(crate) struct JstackAnalysisTarget {
    /// 来源树节点 ID。
    pub source_id: SourceId,
    /// 来源位置；ZIP 成员在读取快照时才解压。
    pub location: SourceLocation,
    /// UI 展示名称。
    pub label: String,
    /// 路径展示文本。
    pub path: String,
}

/// 频率矩阵中单个线程在单个快照中的聚合格子。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackFrequencyCell {
    /// 快照序号，和 `JstackAnalysisResult.snapshots` 对齐。
    pub snapshot_index: usize,
    /// 出现次数；为 0 时表示该线程没有出现在当前快照。
    pub count: usize,
    /// 当前格子的主状态；没有出现时为 `None`。
    pub state: Option<JstackThreadState>,
    /// 当前线程在该快照中的全部堆栈出现记录。
    pub stack_occurrences: Vec<JstackThreadStackOccurrence>,
}

/// 一个格子经过状态选择和堆栈过滤后的展示摘要，不修改原始样本。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct JstackVisibleCell {
    /// 当前可见样本数。
    pub count: usize,
    /// 按可见样本重新计算的主状态；没有可见样本时为空。
    pub state: Option<JstackThreadState>,
    /// 主状态对应的首个可见样本原始序号，从 1 开始，供悬浮预览定位。
    pub representative_occurrence_index: Option<usize>,
}

impl JstackFrequencyCell {
    /// 遍历选中状态且未命中堆栈规则的样本；线程名规则由行级调用方判断。
    ///
    /// `thread_filter` 为空表示关闭配置过滤；返回原始记录引用，保留详情定位序号。
    pub(crate) fn visible_occurrences<'a>(
        &'a self,
        active_states: &'a BTreeSet<JstackThreadState>,
        thread_filter: Option<&'a JstackThreadFilter>,
    ) -> impl Iterator<Item = &'a JstackThreadStackOccurrence> + 'a {
        self.stack_occurrences.iter().filter(move |occurrence| {
            active_states.contains(&occurrence.state)
                && !thread_filter.is_some_and(|filter| filter.matches_stack_occurrence(occurrence))
        })
    }

    /// 汇总可见样本，沿用聚合器的主状态平票优先级，并选择该状态的原始样本作预览。
    ///
    /// 原格子的 count/state 不参与计算，避免被过滤样本继续影响计数或状态颜色。
    pub(crate) fn visible_summary(
        &self,
        active_states: &BTreeSet<JstackThreadState>,
        thread_filter: Option<&JstackThreadFilter>,
    ) -> JstackVisibleCell {
        let mut count = 0;
        let mut state_counts = BTreeMap::new();
        let mut first_occurrence_indices = BTreeMap::new();
        for occurrence in self.visible_occurrences(active_states, thread_filter) {
            count += 1;
            *state_counts.entry(occurrence.state).or_default() += 1;
            first_occurrence_indices
                .entry(occurrence.state)
                .or_insert(occurrence.occurrence_index);
        }
        let state = dominant_state(&state_counts);
        JstackVisibleCell {
            count,
            state,
            representative_occurrence_index: state
                .and_then(|state| first_occurrence_indices.get(&state).copied()),
        }
    }
}

/// 频率矩阵中的线程行。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackFrequencyRow {
    /// 线程名称。
    pub thread_name: String,
    /// 规范化线程 ID 或缺失 ID 的唯一样本标识，避免同名线程被错误合并。
    pub thread_id: String,
    /// 该线程在全部快照中的总出现次数。
    pub total_count: usize,
    /// 每个快照对应一个格子，顺序和快照列一致。
    pub cells: Vec<JstackFrequencyCell>,
}

impl JstackThreadDetail {
    /// 返回适合 UI 展示和复制的线程身份文本。
    pub(crate) fn display_label(&self) -> String {
        thread_display_label(&self.thread_name, &self.thread_id)
    }
}

impl JstackFrequencyRow {
    /// 返回矩阵行使用的线程身份文本。
    pub(crate) fn display_label(&self) -> String {
        thread_display_label(&self.thread_name, &self.thread_id)
    }
}

/// 被跳过或读取失败的快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackSkippedSnapshot {
    /// 来源树节点 ID。
    pub source_id: SourceId,
    /// 来源展示名称。
    pub label: String,
    /// 跳过原因。
    pub reason: String,
}

/// 按分析输入顺序记录首末日志名称，解析失败不会改变用户选择的范围。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackLogRange {
    /// 展开目录后第一个候选日志的展示名称。
    pub first_label: String,
    /// 展开目录后最后一个候选日志的展示名称。
    pub last_label: String,
}

impl JstackLogRange {
    /// 按传入顺序提取首末名称；空输入返回 `None`，单文件的首末名称相同。
    pub(crate) fn from_labels<'a>(labels: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let mut labels = labels.into_iter();
        let first_label = labels.next()?;
        let last_label = labels.last().unwrap_or(first_label);
        Some(Self {
            first_label: first_label.to_string(),
            last_label: last_label.to_string(),
        })
    }
}

/// Jstack 分析结果，包含快照列、线程行和诊断统计。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JstackAnalysisResult {
    /// 完整候选输入的首末日志名称，不因读取或解析失败而缩短。
    pub log_range: Option<JstackLogRange>,
    /// 成功解析的快照列。
    pub snapshots: Vec<JstackSnapshot>,
    /// 按总频率排序后的线程行。
    pub rows: Vec<JstackFrequencyRow>,
    /// 跳过或读取失败的来源列表。
    pub skipped_snapshots: Vec<JstackSkippedSnapshot>,
    /// 所有输入文件数量。
    pub total_files: usize,
    /// 解析到的线程样本总数。
    pub total_samples: usize,
    /// 是否因用户取消而提前结束；为 true 时上面的统计只覆盖取消前已完成的文件。
    pub was_cancelled: bool,
}

/// Jstack 线程过滤器，按线程名关键字和完整线程段片段隐藏分析结果。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct JstackThreadFilter {
    /// 编译后的启用规则，保留原配置列表索引用于命中统计归位。
    rules: Vec<CompiledJstackFilterRule>,
}

/// 编译后的单条 Jstack 过滤规则。
#[derive(Clone, Debug, Eq, PartialEq)]
struct CompiledJstackFilterRule {
    /// 规则在原配置列表中的索引，命中数按该索引写回统计数组。
    config_index: usize,
    /// 编译后的匹配器。
    matcher: JstackFilterMatcher,
}

/// 编译后的 Jstack 规则匹配器。
#[derive(Clone, Debug, Eq, PartialEq)]
enum JstackFilterMatcher {
    /// 线程名匹配；不含通配符按子串，含 `*` 或 `?` 按完整线程名 glob。
    ThreadName(JstackThreadNamePattern),
    /// 归一化后的完整线程段片段，按子串匹配。
    StackSegment(String),
}

/// Jstack 线程名过滤规则，兼容旧版模糊匹配并扩展 `*` / `?` 通配符。
#[derive(Clone, Debug, Eq, PartialEq)]
enum JstackThreadNamePattern {
    /// 不含通配符的旧规则，按子串模糊匹配。
    Contains(String),
    /// 含 `*` 或 `?` 的规则，按完整线程名执行 glob 匹配。
    Wildcard(String),
}

impl JstackThreadFilter {
    /// 从配置规则列表创建过滤器；只编译启用且归一化后非空的规则。
    pub(crate) fn from_rules(rules: &[JstackThreadFilterRule]) -> Self {
        let compiled = rules
            .iter()
            .enumerate()
            .filter_map(|(config_index, rule)| {
                let matcher = compile_jstack_filter_matcher(rule)?;
                Some(CompiledJstackFilterRule {
                    config_index,
                    matcher,
                })
            })
            .collect();
        Self { rules: compiled }
    }

    /// 返回过滤器是否没有任何有效规则。
    pub(crate) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 线程名命中时隐藏整行；堆栈规则仅在至少一个样本且所有样本均被规则覆盖时隐藏整行。
    ///
    /// 空快照不参与判断，不同堆栈规则可以联合覆盖多个样本；保留任一业务样本就保留该行。
    pub(crate) fn matches_row(&self, row: &JstackFrequencyRow) -> bool {
        if self.is_empty() {
            return false;
        }
        if self.matches_thread_name(&row.thread_name) {
            return true;
        }

        let mut occurrences = row
            .cells
            .iter()
            .flat_map(|cell| cell.stack_occurrences.iter())
            .peekable();
        occurrences.peek().is_some()
            && occurrences.all(|occurrence| self.matches_stack_occurrence(occurrence))
    }

    /// 仅判断启用的线程名规则，线程名规则始终作用于整个线程身份。
    pub(crate) fn matches_thread_name(&self, thread_name: &str) -> bool {
        let mut normalized_thread_name: Option<String> = None;
        self.rules.iter().any(|rule| match &rule.matcher {
            JstackFilterMatcher::ThreadName(pattern) => {
                let thread_name =
                    normalized_thread_name.get_or_insert_with(|| thread_name.to_lowercase());
                thread_name_pattern_matches(pattern, thread_name)
            }
            JstackFilterMatcher::StackSegment(_) => false,
        })
    }

    /// 仅判断单个样本是否命中任意启用堆栈规则，不把某次等待状态传播到其他样本。
    pub(crate) fn matches_stack_occurrence(
        &self,
        occurrence: &JstackThreadStackOccurrence,
    ) -> bool {
        self.rules.iter().any(|rule| match &rule.matcher {
            JstackFilterMatcher::ThreadName(_) => false,
            JstackFilterMatcher::StackSegment(pattern) => {
                occurrence.normalized_stack_text.contains(pattern.as_str())
            }
        })
    }

    /// 统计每条启用规则命中过至少一个样本的线程行数；线程名规则直接按行匹配。
    ///
    /// 命中统计不等于整行隐藏数；结果按原配置索引归位，禁用规则为 0，每条规则每行只计一次。
    pub(crate) fn rule_hit_counts(
        &self,
        rows: &[JstackFrequencyRow],
        rule_count: usize,
    ) -> Vec<usize> {
        let mut counts = vec![0_usize; rule_count];
        if self.is_empty() {
            return counts;
        }

        for row in rows {
            let mut normalized_thread_name: Option<String> = None;
            for rule in &self.rules {
                let hit = match &rule.matcher {
                    JstackFilterMatcher::ThreadName(pattern) => {
                        let thread_name = normalized_thread_name
                            .get_or_insert_with(|| row.thread_name.to_lowercase());
                        thread_name_pattern_matches(pattern, thread_name)
                    }
                    JstackFilterMatcher::StackSegment(pattern) => row.cells.iter().any(|cell| {
                        cell.stack_occurrences.iter().any(|occurrence| {
                            occurrence.normalized_stack_text.contains(pattern.as_str())
                        })
                    }),
                };
                if hit {
                    counts[rule.config_index] += 1;
                }
            }
        }
        counts
    }
}

/// 编译单条配置规则；停用或归一化后为空的规则返回 `None`。
fn compile_jstack_filter_matcher(rule: &JstackThreadFilterRule) -> Option<JstackFilterMatcher> {
    if !rule.enabled {
        return None;
    }

    match rule.kind {
        JstackThreadFilterRuleKind::ThreadName => {
            let pattern = rule.pattern.trim().to_lowercase();
            if pattern.is_empty() {
                return None;
            }
            if pattern.contains('*') || pattern.contains('?') {
                Some(JstackFilterMatcher::ThreadName(
                    JstackThreadNamePattern::Wildcard(pattern),
                ))
            } else {
                Some(JstackFilterMatcher::ThreadName(
                    JstackThreadNamePattern::Contains(pattern),
                ))
            }
        }
        JstackThreadFilterRuleKind::StackSegment => {
            // 全空白片段归一化后仍保留换行骨架，编译前按原始内容判空。
            if rule.pattern.trim().is_empty() {
                return None;
            }
            let pattern = normalized_stack_match_text(&rule.pattern);
            Some(JstackFilterMatcher::StackSegment(pattern))
        }
    }
}

/// 判断已小写化的线程名是否命中指定匹配器。
fn thread_name_pattern_matches(
    pattern: &JstackThreadNamePattern,
    normalized_thread_name: &str,
) -> bool {
    match pattern {
        JstackThreadNamePattern::Contains(pattern) => {
            normalized_thread_name.contains(pattern.as_str())
        }
        JstackThreadNamePattern::Wildcard(pattern) => {
            wildcard_pattern_matches(pattern, normalized_thread_name)
        }
    }
}

/// 增量 Jstack 解析器，避免分析大文件时先拼接完整日志文本。
#[derive(Debug)]
struct JstackSnapshotParser {
    /// 已完成解析的线程样本。
    samples: Vec<JstackThreadSample>,
    /// 当前正在收集的线程名和线程 ID。
    current_thread: Option<(String, String)>,
    /// 当前线程块解析到的状态。
    current_state: JstackThreadState,
    /// 当前线程块原始堆栈行。
    current_stack_lines: Vec<String>,
}

impl Default for JstackSnapshotParser {
    /// 创建空解析器，并把当前状态初始化为 `OTHER` 作为缺失状态的兜底值。
    fn default() -> Self {
        Self {
            samples: Vec::new(),
            current_thread: None,
            current_state: JstackThreadState::Other,
            current_stack_lines: Vec::new(),
        }
    }
}

/// 单个快照中某线程的聚合缓存。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct JstackSnapshotThreadAggregate {
    /// 按线程状态统计出现次数，用于选择格子主状态。
    state_counts: BTreeMap<JstackThreadState, usize>,
    /// 同一快照内该线程的全部堆栈块。
    stack_occurrences: Vec<JstackThreadStackOccurrence>,
}

impl JstackAnalysisResult {
    /// 返回成功快照数量。
    pub(crate) fn snapshot_count(&self) -> usize {
        self.snapshots.len()
    }

    /// 返回不同线程数量。
    pub(crate) fn thread_count(&self) -> usize {
        self.rows.len()
    }

    /// 返回跳过文件数量。
    pub(crate) fn skipped_count(&self) -> usize {
        self.skipped_snapshots.len()
    }
}

/// 从多个来源读取并分析 Jstack 快照。
///
/// 参数说明：
/// - `targets`：按来源树顺序排列的分析目标。
/// - `default_encoding`：日志读取兜底编码。
/// - `loader_config`：目录递归与符号链接策略。
/// - `cancel_token`：目录枚举、文件解压和解析均可取消，已完成的快照仍然返回。
///
/// 返回值：可直接供 UI 渲染的频率矩阵结果，`was_cancelled` 标记是否被用户取消。
pub(crate) fn analyze_jstack_targets(
    targets: Vec<JstackAnalysisTarget>,
    default_encoding: String,
    loader_config: LoaderConfig,
    cancel_token: Arc<AtomicBool>,
) -> JstackAnalysisResult {
    let mut snapshot_targets = Vec::new();
    let mut snapshots = Vec::new();
    let mut skipped_snapshots = Vec::new();
    let mut was_cancelled = false;

    for target in targets {
        // 目录展开可能递归大量文件；取消后不再继续展开剩余目标。
        if cancel_token.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }
        match expand_jstack_target(target, &loader_config, &cancel_token) {
            Ok(Some(mut expanded)) => snapshot_targets.append(&mut expanded),
            Ok(None) => {
                was_cancelled = true;
                break;
            }
            Err((source_id, label, reason)) => skipped_snapshots.push(JstackSkippedSnapshot {
                source_id,
                label,
                reason,
            }),
        }
    }

    let total_files = snapshot_targets.len();
    // 必须在读取前保存完整输入范围；首尾日志即使无效，也仍属于本次分析选择。
    let log_range =
        JstackLogRange::from_labels(snapshot_targets.iter().map(|target| target.label.as_str()));
    for target in snapshot_targets {
        if cancel_token.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }
        let result = read_jstack_snapshot(target.clone(), &default_encoding, &cancel_token);
        // 即使最后一个成员在解压或建立行索引时取消，也不能记为文件损坏。
        if cancel_token.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }
        match result {
            Ok(snapshot) if snapshot.samples.is_empty() => {
                skipped_snapshots.push(JstackSkippedSnapshot {
                    source_id: target.source_id,
                    label: target.label,
                    reason: "未解析到 Jstack 线程".to_string(),
                });
            }
            Ok(snapshot) => snapshots.push(snapshot),
            Err(error) => skipped_snapshots.push(JstackSkippedSnapshot {
                source_id: target.source_id,
                label: target.label,
                reason: error.to_string(),
            }),
        }
    }

    let mut result = build_analysis_result(snapshots, skipped_snapshots, total_files);
    result.log_range = log_range;
    result.was_cancelled = was_cancelled;
    result
}

/// 目录按完整路径展开为独立的快照目标，取消时不发布部分候选。
fn expand_jstack_target(
    target: JstackAnalysisTarget,
    loader_config: &LoaderConfig,
    cancel_token: &AtomicBool,
) -> std::result::Result<Option<Vec<JstackAnalysisTarget>>, (SourceId, String, String)> {
    let path = target.location.path();
    if !path.is_dir() {
        return Ok(Some(vec![target]));
    }

    let Some(files) = collect_analysis_files(
        &target.location,
        loader_config.follow_symlinks,
        is_jstack_candidate_file,
        cancel_token,
    )
    .map_err(|error| {
        (
            target.source_id,
            target.label.clone(),
            format!("读取 Jstack 目录失败：{error}"),
        )
    })?
    else {
        return Ok(None);
    };
    let mut targets = Vec::with_capacity(files.len());
    for location in files {
        if cancel_token.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(file) = jstack_file_target(target.source_id, location) {
            targets.push(file);
        }
    }
    Ok(Some(targets))
}

/// 判断文件是否值得作为 Jstack 快照尝试解析。
///
/// 压缩包不再进入目录递归候选：来源树加载时已把可展开压缩包枚举为内部条目，
/// 目录递归若再把压缩包当普通文件读取会得到二进制噪声。
fn is_jstack_candidate_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            let extension = extension.to_ascii_lowercase();
            JSTACK_TEXT_EXTENSIONS.contains(&extension.as_str())
        })
        .unwrap_or(false)
}

/// 只从工作路径生成标签，保留成员的真实读取位置。
fn jstack_file_target(
    source_id: SourceId,
    location: SourceLocation,
) -> Option<JstackAnalysisTarget> {
    let label = location.path().file_name()?.to_string_lossy().to_string();

    Some(JstackAnalysisTarget {
        source_id,
        label,
        path: location.display_path(),
        location,
    })
}

/// 解析单份 Jstack 文本。
///
/// 参数说明：
/// - `source_id`：来源树节点 ID。
/// - `label`：来源展示名称。
/// - `path`：路径展示文本。
/// - `text`：完整日志文本。
///
/// 返回值：一个快照的线程样本列表。
#[cfg(test)]
pub(crate) fn parse_jstack_snapshot(
    source_id: SourceId,
    label: impl Into<String>,
    path: impl Into<String>,
    text: &str,
) -> JstackSnapshot {
    let mut parser = JstackSnapshotParser::default();
    for line in text.lines() {
        parser.push_line(line);
    }

    JstackSnapshot {
        source_id,
        label: label.into(),
        path: path.into(),
        samples: parser.finish(),
    }
}

/// 由已解析快照构建频率矩阵。
pub(crate) fn build_analysis_result(
    snapshots: Vec<JstackSnapshot>,
    skipped_snapshots: Vec<JstackSkippedSnapshot>,
    total_files: usize,
) -> JstackAnalysisResult {
    let log_range =
        JstackLogRange::from_labels(snapshots.iter().map(|snapshot| snapshot.label.as_str()));
    let mut thread_identities = BTreeSet::new();
    let mut per_snapshot_threads: Vec<HashMap<(String, String), JstackSnapshotThreadAggregate>> =
        Vec::with_capacity(snapshots.len());
    let mut total_samples = 0_usize;

    for (snapshot_index, snapshot) in snapshots.iter().enumerate() {
        let mut threads = HashMap::<(String, String), JstackSnapshotThreadAggregate>::new();
        for (sample_index, sample) in snapshot.samples.iter().enumerate() {
            // 缺少 ID 无法证明两个同名样本是同一线程，不能跨快照或同一快照内盲目合并。
            let thread_id = if sample.thread_id.is_empty() {
                format!(
                    "未知ID（快照{}，样本{}）",
                    snapshot_index + 1,
                    sample_index + 1
                )
            } else {
                sample.thread_id.clone()
            };
            let thread_identity = (sample.thread_name.clone(), thread_id.clone());
            thread_identities.insert(thread_identity.clone());
            total_samples += 1;
            let aggregate = threads.entry(thread_identity).or_default();
            *aggregate.state_counts.entry(sample.state).or_default() += 1;
            let occurrence_index = aggregate.stack_occurrences.len() + 1;
            aggregate
                .stack_occurrences
                .push(JstackThreadStackOccurrence {
                    snapshot_index,
                    snapshot_label: snapshot.label.clone(),
                    snapshot_path: snapshot.path.clone(),
                    thread_name: sample.thread_name.clone(),
                    thread_id: thread_id.clone(),
                    state: sample.state,
                    occurrence_index,
                    stack_lines: sample.stack_lines.clone(),
                    normalized_stack_text: normalized_stack_search_text(
                        sample.stack_lines.as_ref(),
                    ),
                });
        }
        per_snapshot_threads.push(threads);
    }

    let mut rows = thread_identities
        .into_iter()
        .map(|(thread_name, thread_id)| {
            let mut total_count = 0_usize;
            let cells = per_snapshot_threads
                .iter()
                .enumerate()
                .map(|(snapshot_index, threads)| {
                    let aggregate = threads.get(&(thread_name.clone(), thread_id.clone()));
                    let count = aggregate
                        .map(|aggregate| aggregate.stack_occurrences.len())
                        .unwrap_or_default();
                    total_count += count;
                    JstackFrequencyCell {
                        snapshot_index,
                        count,
                        state: aggregate
                            .and_then(|aggregate| dominant_state(&aggregate.state_counts)),
                        stack_occurrences: aggregate
                            .map(|aggregate| aggregate.stack_occurrences.clone())
                            .unwrap_or_default(),
                    }
                })
                .collect::<Vec<_>>();

            JstackFrequencyRow {
                thread_name,
                thread_id,
                total_count,
                cells,
            }
        })
        .collect::<Vec<_>>();

    rows.sort_by(|left, right| {
        right
            .total_count
            .cmp(&left.total_count)
            .then_with(|| left.thread_name.cmp(&right.thread_name))
            .then_with(|| left.thread_id.cmp(&right.thread_id))
    });

    JstackAnalysisResult {
        log_range,
        snapshots,
        rows,
        skipped_snapshots,
        total_files,
        total_samples,
        // 取消状态由调用方在聚合完成后写入，聚合函数本身不感知取消。
        was_cancelled: false,
    }
}

/// 读取一个来源并解析为快照。
fn read_jstack_snapshot(
    target: JstackAnalysisTarget,
    default_encoding: &str,
    cancel_token: &AtomicBool,
) -> Result<JstackSnapshot> {
    let handle = LogFileReader::open_with_preview(
        OpenLogRequest {
            location: target.location,
            label: target.label.clone(),
            default_encoding: default_encoding.to_string(),
        },
        cancel_token,
        None,
    )?;
    let samples = parse_jstack_document(handle.document(), cancel_token)?;
    Ok(JstackSnapshot {
        source_id: target.source_id,
        label: target.label,
        path: target.path,
        samples,
    })
}

/// 按批次读取日志文档并增量解析 Jstack，避免把完整日志拼成一个大字符串。
fn parse_jstack_document(
    document: &LogDocument,
    cancel_token: &AtomicBool,
) -> Result<Vec<JstackThreadSample>> {
    let mut parser = JstackSnapshotParser::default();
    let line_count = document.line_count();
    let mut start_line = 0_usize;
    const READ_BATCH_LINES: usize = 4096;

    while start_line < line_count {
        if cancel_token.load(Ordering::Relaxed) {
            anyhow::bail!("已取消 Jstack 分析");
        }
        let lines = document.lines(start_line, READ_BATCH_LINES)?;
        if lines.is_empty() {
            break;
        }
        for line in &lines {
            parser.push_line(&line.text);
        }
        start_line += lines.len();
    }

    Ok(parser.finish())
}

impl JstackSnapshotParser {
    /// 追加一行 Jstack 文本并更新当前线程块状态。
    fn push_line(&mut self, line: &str) {
        if let Some((thread_name, thread_id)) = parse_thread_header(line) {
            self.flush_current_thread();
            self.current_thread = Some((thread_name, thread_id));
            self.current_state = JstackThreadState::Other;
            self.current_stack_lines.push(line.to_string());
            return;
        }

        if self.current_thread.is_some() {
            // 当前线程块内的所有原始行都保留下来，详情窗口可以直接展示完整上下文。
            self.current_stack_lines.push(line.to_string());
            if let Some((_, state_text)) = line.split_once("java.lang.Thread.State:") {
                self.current_state = JstackThreadState::from_state_text(state_text);
            }
        }
    }

    /// 完成解析并返回线程样本。
    fn finish(mut self) -> Vec<JstackThreadSample> {
        self.flush_current_thread();
        self.samples
    }

    /// 把当前线程块写入结果，并清空临时状态。
    fn flush_current_thread(&mut self) {
        flush_thread_sample(
            &mut self.samples,
            self.current_thread.take(),
            self.current_state,
            std::mem::take(&mut self.current_stack_lines),
        );
    }
}

/// 把当前线程写入样本列表。
fn flush_thread_sample(
    samples: &mut Vec<JstackThreadSample>,
    thread_identity: Option<(String, String)>,
    state: JstackThreadState,
    stack_lines: Vec<String>,
) {
    if let Some((thread_name, thread_id)) = thread_identity {
        samples.push(JstackThreadSample {
            thread_name,
            thread_id,
            state,
            stack_lines: Arc::from(stack_lines),
        });
    }
}

/// 解析行首双引号中的线程名，并提取规范化线程 ID 作为稳定身份。
fn parse_thread_header(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('"') {
        return None;
    }

    let rest = &trimmed[1..];
    let end = rest.find('"')?;
    let thread_name = &rest[..end];
    if thread_name.is_empty() {
        None
    } else {
        let header_tail = rest[end + 1..].trim_start();
        Some((thread_name.to_string(), parse_thread_id(header_tail)))
    }
}

/// 拼出 UI 展示用线程身份；只有尚未聚合的空 ID 才仅显示线程名。
fn thread_display_label(thread_name: &str, thread_id: &str) -> String {
    if thread_id.is_empty() {
        thread_name.to_string()
    } else {
        format!("{thread_name} · {thread_id}")
    }
}

/// 从线程头提取稳定 ID，不把 CPU 时间、优先级或可选辅助字段并入身份。
///
/// `#N` 与 `id=N`（包括带引号、大小写及等号两侧空白）均表示 Java 线程 ID；
/// 缺少 Java ID 时依次使用 tid、nid。数字统一解析，避免前导零和进制差异拆分同一身份。
fn parse_thread_id(header_tail: &str) -> String {
    let bytes = header_tail.as_bytes();
    let mut java_id = ThreadIdCandidate::default();
    let mut vm_id = ThreadIdCandidate::default();
    let mut native_id = ThreadIdCandidate::default();
    let mut index = 0;
    while index < bytes.len() {
        while bytes
            .get(index)
            .is_some_and(|byte| is_header_separator(*byte))
        {
            index += 1;
        }
        if index == bytes.len() {
            break;
        }
        if bytes[index] == b'#' {
            let start = index + 1;
            index = header_token_end(bytes, start);
            if let Some(value) = normalize_thread_id_number(&header_tail[start..index]) {
                java_id.record(value);
            }
            continue;
        }
        let key_start = index;
        while bytes.get(index).is_some_and(|byte| {
            !is_header_separator(*byte) && !matches!(*byte, b'=' | b'"' | b'\'')
        }) {
            index += 1;
        }
        if index == key_start {
            // 跳过完整未知 token（含引号内容），不能把字段值内部的 id= 当成线程属性。
            index = read_header_value(header_tail, index).1.max(index + 1);
            continue;
        }
        let key = &header_tail[key_start..index];
        let key_end = index;
        while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            if index == key_end {
                index = header_token_end(bytes, index);
            }
            continue;
        }
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
            index += 1;
        }
        let (value, end) = read_header_value(header_tail, index);
        index = end;
        let Some(value) = value.and_then(normalize_thread_id_number) else {
            continue;
        };
        if key.eq_ignore_ascii_case("id") {
            java_id.record(value);
        } else if key.eq_ignore_ascii_case("tid") {
            vm_id.record(value);
        } else if key.eq_ignore_ascii_case("nid") {
            native_id.record(value);
        }
    }
    // 只判断当前权威字段的歧义；已知 Java ID 不应受可选 VM 或原生字段变化影响。
    for (candidate, prefix) in [(java_id, "#"), (vm_id, "tid="), (native_id, "nid=")] {
        match candidate {
            ThreadIdCandidate::Value(value) => {
                return if prefix == "#" {
                    format!("#{value}")
                } else {
                    format!("{prefix}0x{value:x}")
                };
            }
            ThreadIdCandidate::Conflicting => return String::new(),
            ThreadIdCandidate::Missing => {}
        }
    }
    String::new()
}

/// 单个 ID 属性的候选值；重复但不一致的字段会保留歧义，不能悄悄覆盖。
#[derive(Default)]
enum ThreadIdCandidate {
    #[default]
    Missing,
    Value(u128),
    Conflicting,
}

impl ThreadIdCandidate {
    /// 同类字段重复且不一致时保留歧义，不以最后一个值覆盖先前身份。
    fn record(&mut self, value: u128) {
        match self {
            Self::Missing => *self = Self::Value(value),
            Self::Value(previous) if *previous != value => *self = Self::Conflicting,
            _ => {}
        }
    }
}

/// 只接受完整的无符号十进制或十六进制数；拒绝空值、负数、尾随文本与溢出。
fn normalize_thread_id_number(value: &str) -> Option<u128> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        u128::from_str_radix(hex, 16).ok()
    } else {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    }
}

/// 读取带引号或普通属性值；未闭合引号和紧随引号的非法后缀不作为有效 ID。
fn read_header_value(header: &str, start: usize) -> (Option<&str>, usize) {
    let bytes = header.as_bytes();
    if matches!(bytes.get(start), Some(b'"' | b'\'')) {
        let quote = bytes[start];
        let mut end = start + 1;
        while end < bytes.len() && bytes[end] != quote {
            if bytes[end] == b'\\' && end + 1 < bytes.len() {
                end += 2;
            } else {
                end += 1;
            }
        }
        if end == bytes.len() {
            return (None, end);
        }
        if bytes
            .get(end + 1)
            .is_some_and(|byte| !is_header_separator(*byte))
        {
            return (None, header_token_end(bytes, end + 1));
        }
        (Some(&header[start + 1..end]), end + 1)
    } else {
        let end = header_token_end(bytes, start);
        (Some(&header[start..end]), end)
    }
}

/// 线程头属性之间允许空白、逗号和分号，其他字符仍属于值本身。
fn is_header_separator(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b',' | b';')
}

/// 跳过完整 token，内部引号中的空白不能成为边界，避免把未知字段内容误读为新属性。
fn header_token_end(bytes: &[u8], mut index: usize) -> usize {
    let mut quote = None;
    while let Some(byte) = bytes.get(index).copied() {
        if let Some(active_quote) = quote {
            if byte == b'\\' && index + 1 < bytes.len() {
                index += 2;
                continue;
            }
            if byte == active_quote {
                quote = None;
            }
        } else if is_header_separator(byte) {
            break;
        } else if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
        }
        index += 1;
    }
    index
}

/// 根据状态出现次数选择主状态，平票时使用业务优先级。
fn dominant_state(state_counts: &BTreeMap<JstackThreadState, usize>) -> Option<JstackThreadState> {
    state_counts
        .iter()
        .max_by(|(left_state, left_count), (right_state, right_count)| {
            left_count.cmp(right_count).then_with(|| {
                right_state
                    .tie_break_priority()
                    .cmp(&left_state.tie_break_priority())
            })
        })
        .map(|(state, _)| *state)
}

/// 拆分旧版线程段过滤配置：`||` 分隔和 `\n`、`\t` 转义还原后按空行分块，供配置迁移复用。
pub(crate) fn legacy_stack_segment_filter_blocks(raw: &str) -> Vec<String> {
    let legacy_delimiter_normalized = raw.replace("||", "\n\n");
    let unescaped = unescape_stack_filter_pattern(&legacy_delimiter_normalized);
    split_stack_segment_filter_blocks(&unescaped)
}

/// 按空行切分完整线程段过滤配置，忽略连续空行产生的空片段。
///
/// 说明：标准 jstack 在线程块内部也可能包含空行，例如 `Locked ownable
/// synchronizers` 段前的空行；这些续段不应被拆成独立过滤条件，否则会让
/// `- None` 这类通用文本误过滤大量线程。
pub(crate) fn split_stack_segment_filter_blocks(raw: &str) -> Vec<String> {
    let lines = raw.lines().collect::<Vec<_>>();
    let mut blocks = Vec::new();
    let mut current_lines = Vec::new();

    for (line_index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            if stack_segment_blank_line_should_split(&lines, line_index) {
                push_stack_segment_filter_block(&mut blocks, &mut current_lines);
            } else if !current_lines.is_empty() {
                current_lines.push(String::new());
            }
        } else {
            current_lines.push((*line).to_string());
        }
    }
    push_stack_segment_filter_block(&mut blocks, &mut current_lines);

    blocks
}

/// 判断当前空行是否是真正的多个过滤块分隔符。
fn stack_segment_blank_line_should_split(lines: &[&str], line_index: usize) -> bool {
    next_non_empty_line_after(lines, line_index)
        .is_some_and(|line| !is_jstack_thread_block_continuation_after_blank(line))
}

/// 查找当前行之后的下一个非空行。
fn next_non_empty_line_after<'a>(lines: &'a [&str], line_index: usize) -> Option<&'a str> {
    lines
        .iter()
        .skip(line_index + 1)
        .find(|line| !line.trim().is_empty())
        .copied()
}

/// 识别标准 jstack 在线程块内部空行之后的续段标题或条目。
fn is_jstack_thread_block_continuation_after_blank(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("Locked ownable synchronizers:")
        || trimmed.starts_with("Locked synchronizers:")
        || trimmed.starts_with("JNI global references:")
        || trimmed.starts_with("JNI weak global references:")
        || trimmed.starts_with("- ")
}

/// 将当前收集的线程段写入结果，并清空临时行缓存。
fn push_stack_segment_filter_block(blocks: &mut Vec<String>, current_lines: &mut Vec<String>) {
    if current_lines.is_empty() {
        return;
    }

    let block = current_lines.join("\n");
    if !block.trim().is_empty() {
        blocks.push(block);
    }
    current_lines.clear();
}

/// 锁地址归一化正则；统一在首次使用时编译，避免热路径重复构建。
static LOCK_ADDRESS_PATTERN: OnceLock<regex::Regex> = OnceLock::new();

/// 归一化堆栈匹配文本：统一小写、去除行首缩进差异、锁地址 <0x十六进制> 归一为 <0x>，
/// 让从不同来源复制的线程段规则都能稳定匹配真实堆栈。
fn normalized_stack_match_text(text: &str) -> String {
    let lowercased = text.to_lowercase();
    let lock_normalized = normalize_lock_addresses(&lowercased);
    lock_normalized
        .lines()
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把 `<0x十六进制>` 锁地址替换为 `<0x>`，消除不同 dump 之间的具体地址差异。
fn normalize_lock_addresses(text: &str) -> String {
    let pattern = LOCK_ADDRESS_PATTERN
        .get_or_init(|| regex::Regex::new(r"<0x[0-9a-f]+>").expect("锁地址归一化正则应可编译"));
    pattern.replace_all(text, "<0x>").into_owned()
}

/// 生成线程块过滤专用文本；分析阶段预计算一次，后续矩阵渲染只做包含判断。
fn normalized_stack_search_text(stack_lines: &[String]) -> Arc<str> {
    Arc::<str>::from(normalized_stack_match_text(&stack_lines.join("\n")))
}

/// 把设置页单行输入中的转义字符还原为真实线程段字符。
fn unescape_stack_filter_pattern(pattern: &str) -> String {
    pattern
        .replace("\\r\\n", "\n")
        .replace("\\n", "\n")
        .replace("\\t", "\t")
}

/// 使用常见 glob 语义匹配线程名：`*` 匹配任意长度，`?` 匹配单个字符。
fn wildcard_pattern_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let text = text.chars().collect::<Vec<_>>();
    let mut pattern_index = 0_usize;
    let mut text_index = 0_usize;
    let mut star_index = None;
    let mut match_after_star = 0_usize;

    while text_index < text.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == '*' {
            star_index = Some(pattern_index);
            pattern_index += 1;
            match_after_star = text_index;
        } else if let Some(star_index) = star_index {
            pattern_index = star_index + 1;
            match_after_star += 1;
            text_index = match_after_star;
        } else {
            return false;
        }
    }

    pattern[pattern_index..]
        .iter()
        .all(|character| *character == '*')
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::config::paths::{isolated_test_dir, isolated_test_file_path};
    use crate::loader::SourceLocation;

    use super::*;

    /// 构造一个永不取消的取消标记，供不关注取消路径的用例复用。
    fn test_cancel_token() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// 构造一条线程名过滤规则。
    fn thread_name_rule(pattern: &str) -> JstackThreadFilterRule {
        JstackThreadFilterRule {
            enabled: true,
            kind: JstackThreadFilterRuleKind::ThreadName,
            pattern: pattern.to_string(),
        }
    }

    /// 构造一条线程段过滤规则。
    fn stack_segment_rule(pattern: &str) -> JstackThreadFilterRule {
        JstackThreadFilterRule {
            enabled: true,
            kind: JstackThreadFilterRuleKind::StackSegment,
            pattern: pattern.to_string(),
        }
    }

    /// 解析并聚合单个快照文本，供过滤匹配测试复用。
    fn analyze_single_snapshot(text: &str) -> crate::analysis::jstack::JstackAnalysisResult {
        let snapshot = parse_jstack_snapshot(SourceId(1), "filter.log", "/tmp/filter.log", text);
        build_analysis_result(vec![snapshot], Vec::new(), 1)
    }

    /// 按输入顺序聚合快照，线程头保持一致以复现同一线程跨快照的状态变化。
    fn analyze_filter_snapshots(texts: &[&str]) -> JstackAnalysisResult {
        let snapshots = texts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                parse_jstack_snapshot(
                    SourceId(index + 1),
                    format!("snapshot-{index}.log"),
                    format!("/tmp/snapshot-{index}.log"),
                    text,
                )
            })
            .collect();
        build_analysis_result(snapshots, Vec::new(), texts.len())
    }

    /// 构造同一线程身份的一次出现；堆栈内容决定该样本是否属于应隐藏的等待段。
    fn filter_thread_sample(state: &str, frame: &str) -> String {
        format!("\"http-worker\" #42\njava.lang.Thread.State: {state}\nat {frame}\n")
    }

    /// 在分析结果中查找指定线程名所在的行。
    fn row_by_name<'a>(
        result: &'a crate::analysis::jstack::JstackAnalysisResult,
        thread_name: &str,
    ) -> &'a crate::analysis::jstack::JstackFrequencyRow {
        result
            .rows
            .iter()
            .find(|row| row.thread_name == thread_name)
            .unwrap_or_else(|| panic!("应存在 {thread_name} 行"))
    }

    /// 返回标准 Jstack 文本片段。
    fn sample_jstack_text() -> &'static str {
        r#""main" #1 prio=5 os_prio=31 tid=0x0000000149010000 nid=0x1703 runnable [0x000000016f4a7000]
   java.lang.Thread.State: RUNNABLE
        at app.Main.run(Main.java:10)

"worker-1" #2 prio=5 tid=0x0000000149011000 nid=0x1707 waiting on condition
   java.lang.Thread.State: WAITING (parking)
        at jdk.internal.misc.Unsafe.park(Native Method)

"blocked-1" #3 prio=5 tid=0x0000000149012000 nid=0x1708 waiting for monitor entry
   java.lang.Thread.State: BLOCKED (on object monitor)
"#
    }

    /// 文件名范围只保留输入首末，不排序；空输入和单文件不需要特殊展示占位值。
    #[test]
    fn log_range_preserves_input_order_and_empty_single_boundaries() {
        assert_eq!(JstackLogRange::from_labels(std::iter::empty()), None);
        assert_eq!(
            JstackLogRange::from_labels(["线程.log"]),
            Some(JstackLogRange {
                first_label: "线程.log".to_string(),
                last_label: "线程.log".to_string(),
            })
        );
        assert_eq!(
            JstackLogRange::from_labels(["z.log", "middle.log", "a.log"]),
            Some(JstackLogRange {
                first_label: "z.log".to_string(),
                last_label: "a.log".to_string(),
            })
        );
        assert_eq!(
            build_analysis_result(Vec::new(), Vec::new(), 0).log_range,
            None
        );
    }

    /// 验证标准 Jstack 能解析线程名和状态。
    #[test]
    fn parses_standard_jstack_threads() {
        let snapshot =
            parse_jstack_snapshot(SourceId(1), "one.log", "/tmp/one.log", sample_jstack_text());

        assert_eq!(snapshot.samples.len(), 3);
        assert_eq!(snapshot.samples[0].thread_name, "main");
        assert_eq!(snapshot.samples[0].thread_id, "#1");
        assert!(snapshot.samples[0].stack_lines[0].contains("tid=0x0000000149010000"));
        assert_eq!(snapshot.samples[0].state, JstackThreadState::Runnable);
        assert!(snapshot.samples[0].stack_lines[0].contains("\"main\""));
        assert!(
            snapshot.samples[0]
                .stack_lines
                .iter()
                .any(|line| line.contains("app.Main.run"))
        );
        assert_eq!(snapshot.samples[1].thread_name, "worker-1");
        assert_eq!(snapshot.samples[1].state, JstackThreadState::Waiting);
        assert_eq!(snapshot.samples[2].state, JstackThreadState::Blocked);
    }

    /// 验证缺失或未知状态会归为 OTHER。
    #[test]
    fn parses_missing_and_unknown_state_as_other() {
        let snapshot = parse_jstack_snapshot(
            SourceId(1),
            "bad.log",
            "/tmp/bad.log",
            r#""no-state" #1 tid=0x1
        at app.Main.run(Main.java:10)
"unknown-state" #2 tid=0x2
   java.lang.Thread.State: VIRTUAL_WAITING
"#,
        );

        assert_eq!(snapshot.samples.len(), 2);
        assert!(
            snapshot
                .samples
                .iter()
                .all(|sample| sample.state == JstackThreadState::Other)
        );
    }

    /// 验证空文件和非 Jstack 文本不会产生线程样本。
    #[test]
    fn ignores_empty_and_non_jstack_text() {
        let empty = parse_jstack_snapshot(SourceId(1), "empty.log", "/tmp/empty.log", "");
        let plain = parse_jstack_snapshot(SourceId(2), "plain.log", "/tmp/plain.log", "INFO hello");

        assert!(empty.samples.is_empty());
        assert!(plain.samples.is_empty());
    }

    /// 验证同名同 ID 线程会累加频率，同名不同 ID 线程会拆成独立行。
    #[test]
    fn aggregates_duplicate_thread_names() {
        let snapshot = parse_jstack_snapshot(
            SourceId(1),
            "dup.log",
            "/tmp/dup.log",
            r#""pool-1" #1
   java.lang.Thread.State: RUNNABLE
"pool-1" #1
   java.lang.Thread.State: BLOCKED (on object monitor)
"pool-1" #2
   java.lang.Thread.State: RUNNABLE
"pool-2" #3
   java.lang.Thread.State: TIMED_WAITING (sleeping)
"#,
        );
        let result = build_analysis_result(vec![snapshot], Vec::new(), 1);

        let pool_1 = result
            .rows
            .iter()
            .find(|row| row.thread_name == "pool-1" && row.thread_id.contains("#1"))
            .expect("应存在同名线程聚合行");
        assert_eq!(pool_1.total_count, 2);
        assert_eq!(pool_1.cells[0].count, 2);
        assert_eq!(pool_1.cells[0].state, Some(JstackThreadState::Blocked));
        assert_eq!(pool_1.cells[0].stack_occurrences.len(), 2);
        assert_eq!(pool_1.cells[0].stack_occurrences[1].occurrence_index, 2);
        let pool_1_other_id = result
            .rows
            .iter()
            .find(|row| row.thread_name == "pool-1" && row.thread_id.contains("#2"))
            .expect("同名不同 ID 线程应拆成独立行");
        assert_eq!(pool_1_other_id.total_count, 1);
    }

    /// 兼容 HotSpot、ThreadMXBean 和带引号 id 属性，数值格式差异不能制造不同身份。
    #[test]
    fn parses_and_normalizes_supported_thread_id_headers() {
        for (tail, expected) in [
            ("#00042 prio=5 tid=0x000A nid=27", "#42"),
            (r#"id="00042" CPU Time=12.3ms"#, "#42"),
            ("Id = '42' RUNNABLE", "#42"),
            ("ID=0X002A, CPU Time=1", "#42"),
            ("#42 id=42 tid=0xA", "#42"),
            ("#42 tid=1 tid=2 nid=3 nid=4", "#42"),
            ("TID = \"0X000A\", nid=11", "tid=0xa"),
            ("tid=10", "tid=0xa"),
            ("nid='00027'", "nid=0x1b"),
            ("NID=0X001B;", "nid=0x1b"),
            ("id=invalid tid=0x10", "tid=0x10"),
        ] {
            let header = format!("\"同名线程\" {tail}");
            assert_eq!(
                parse_thread_header(&header),
                Some(("同名线程".into(), expected.into())),
                "{tail}"
            );
        }
    }

    /// 未知字段名可包含连字符或 Unicode，引号中的伪 ID 必须整体跳过而不影响后续真实 ID。
    #[test]
    fn ignores_id_text_inside_unknown_quoted_attributes() {
        for attribute in [
            r#"label-text="worker id=12 metadata""#,
            r#"标签="worker id=12 metadata""#,
            r#"标签-name = 'worker #12 tid=0x22 metadata'"#,
            r#"label-text="escaped\" id=12 metadata""#,
            r#"unknown"worker id=12 metadata""#,
        ] {
            assert_eq!(parse_thread_id(attribute), "", "{attribute}");
            assert_eq!(
                parse_thread_id(&format!(r#"{attribute} id="128264""#)),
                "#128264",
                "{attribute}"
            );
            assert_eq!(
                parse_thread_id(&format!("#128264 {attribute}")),
                "#128264",
                "{attribute}"
            );
        }
    }

    /// 原始完整头保留在堆栈中，辅助字段变化不应拆分已知 Java ID。
    #[test]
    fn stable_java_id_survives_optional_native_metadata_changes() {
        let result = analyze_filter_snapshots(&[
            "\"worker\" #42 tid=0x01 nid=0x02 prio=5\njava.lang.Thread.State: RUNNABLE",
            "\"worker\" id=\"00042\" CPU Time=8ms\njava.lang.Thread.State: WAITING",
            "\"worker\" Id = 0x2a tid=0x99 nid=0xAA\njava.lang.Thread.State: BLOCKED",
        ]);
        assert_eq!(result.rows.len(), 1);
        let row = &result.rows[0];
        assert_eq!(row.thread_id, "#42");
        assert_eq!(row.total_count, 3);
        assert_eq!(
            row.cells.iter().map(|cell| cell.count).collect::<Vec<_>>(),
            vec![1, 1, 1]
        );
        assert!(row.cells[2].stack_occurrences[0].stack_lines[0].contains("nid=0xAA"));
    }

    /// 同名不同 quoted id 在同一快照和跨快照均分开，同身份重复出现的序号仍连续。
    #[test]
    fn quoted_ids_split_same_name_threads_and_keep_cell_occurrence_indices() {
        let first = r#""SJ-SyncData-1" id="128264" CPU Time=1ms
java.lang.Thread.State: RUNNABLE
"SJ-SyncData-1" id="128263" CPU Time=2ms
java.lang.Thread.State: WAITING
"SJ-SyncData-1" id="128264" CPU Time=3ms
java.lang.Thread.State: BLOCKED"#;
        let second = r#""SJ-SyncData-1" Id=128263
java.lang.Thread.State: RUNNABLE
"SJ-SyncData-1" #128265
java.lang.Thread.State: RUNNABLE"#;
        let result = analyze_filter_snapshots(&[first, second]);
        assert_eq!(result.rows.len(), 3);
        let counts = result
            .rows
            .iter()
            .map(|row| {
                (
                    row.thread_id.as_str(),
                    row.cells.iter().map(|cell| cell.count).collect::<Vec<_>>(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(counts["#128264"], vec![2, 0]);
        assert_eq!(counts["#128263"], vec![1, 1]);
        assert_eq!(counts["#128265"], vec![0, 1]);
        let repeated = result
            .rows
            .iter()
            .find(|row| row.thread_id == "#128264")
            .unwrap();
        assert_eq!(
            repeated.cells[0]
                .stack_occurrences
                .iter()
                .map(|occurrence| occurrence.occurrence_index)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(
            repeated.cells[0]
                .stack_occurrences
                .iter()
                .all(|occurrence| occurrence.thread_id == repeated.thread_id)
        );
    }

    /// 缺失、非法和矛盾 ID 都不猜测身份，不能与同名已知 ID 或其他未知样本合并。
    #[test]
    fn missing_or_invalid_ids_are_kept_as_separate_samples() {
        for tail in [
            "",
            "#",
            "id=\"\"",
            "id=-1",
            "id=12suffix",
            "id=0x",
            "id=\"12\"suffix",
            "id=\"12",
            "id=340282366920938463463374607431768211456",
            "notid=12 worker#13",
            "label=\"id=12\"",
            r#"label="text\" id=12 ""#,
            "#12 id=13",
            "tid=1 tid=2",
        ] {
            assert_eq!(parse_thread_id(tail), "", "{tail}");
        }
        let result = analyze_filter_snapshots(&[
            "\"same\"\njava.lang.Thread.State: RUNNABLE\n\"same\" id=\"\"\njava.lang.Thread.State: RUNNABLE\n\"same\" id=12\njava.lang.Thread.State: RUNNABLE",
            "\"same\"\njava.lang.Thread.State: RUNNABLE\n\"same\" #12\njava.lang.Thread.State: RUNNABLE",
        ]);
        assert_eq!(result.rows.len(), 4);
        let known = result
            .rows
            .iter()
            .find(|row| row.thread_id == "#12")
            .unwrap();
        assert_eq!(known.total_count, 2);
        let unknown = result
            .rows
            .iter()
            .filter(|row| row.thread_id.starts_with("未知ID"))
            .collect::<Vec<_>>();
        assert_eq!(unknown.len(), 3);
        assert_eq!(
            unknown
                .iter()
                .map(|row| &row.thread_id)
                .collect::<BTreeSet<_>>()
                .len(),
            3
        );
        assert!(unknown.iter().all(|row| row.total_count == 1
            && row.cells.iter().map(|cell| cell.count).sum::<usize>() == 1));
        assert!(result.snapshots[0].samples[0].thread_id.is_empty());
    }

    /// 后备 ID 保留类型命名空间，数值相同不代表 Java ID、VM 地址和原生 ID 是同一身份。
    #[test]
    fn fallback_ids_normalize_values_without_crossing_id_namespaces() {
        let result = analyze_filter_snapshots(&[
            "\"same\" tid=0X000A\n\"same\" nid=10\n\"same\" id=10",
            "\"same\" tid=10\n\"same\" nid=0x000a\n\"different-name\" id=10",
        ]);
        assert_eq!(result.rows.len(), 4);
        for id in ["tid=0xa", "nid=0xa"] {
            let row = result
                .rows
                .iter()
                .find(|row| row.thread_name == "same" && row.thread_id == id)
                .unwrap();
            assert_eq!(row.total_count, 2);
        }
        assert_eq!(
            result
                .rows
                .iter()
                .filter(|row| row.thread_id == "#10")
                .count(),
            2
        );
    }

    /// 身份规范化不改变缺席快照与按样本堆栈过滤的可见语义。
    #[test]
    fn normalized_identity_keeps_busy_sample_visible_with_idle_and_missing_snapshots() {
        let filter = JstackThreadFilter::from_rules(&[stack_segment_rule("app.Idle.wait")]);
        let result = analyze_filter_snapshots(&[
            "\"same\" id=\"42\"\njava.lang.Thread.State: WAITING\nat app.Idle.wait(Idle.java:1)",
            "\"other\" id=7\njava.lang.Thread.State: RUNNABLE",
            "\"same\" #42\njava.lang.Thread.State: RUNNABLE\nat app.Business.run(Business.java:1)",
        ]);
        let row = result
            .rows
            .iter()
            .find(|row| row.thread_id == "#42")
            .unwrap();
        assert!(!filter.matches_row(row));
        let states = [JstackThreadState::Runnable, JstackThreadState::Waiting]
            .into_iter()
            .collect();
        assert_eq!(
            row.cells
                .iter()
                .map(|cell| cell.visible_summary(&states, Some(&filter)).count)
                .collect::<Vec<_>>(),
            vec![0, 0, 1]
        );
        assert_eq!(row.cells[1].state, None);
        assert_eq!(
            row.cells[2]
                .visible_summary(&states, Some(&filter))
                .representative_occurrence_index,
            Some(1)
        );
    }

    /// 验证矩阵按快照输入顺序生成列，并按总频率排序行。
    #[test]
    fn builds_frequency_matrix_in_snapshot_order() {
        let first = parse_jstack_snapshot(
            SourceId(1),
            "001.log",
            "/tmp/001.log",
            r#""busy" #1
   java.lang.Thread.State: RUNNABLE
"idle" #2
   java.lang.Thread.State: WAITING (parking)
"#,
        );
        let second = parse_jstack_snapshot(
            SourceId(2),
            "002.log",
            "/tmp/002.log",
            r#""busy" #1
   java.lang.Thread.State: RUNNABLE
"busy" #1
   java.lang.Thread.State: RUNNABLE
"#,
        );
        let result = build_analysis_result(vec![first, second], Vec::new(), 2);

        assert_eq!(result.snapshots[0].label, "001.log");
        assert_eq!(result.snapshots[1].label, "002.log");
        assert_eq!(
            result.log_range,
            Some(JstackLogRange {
                first_label: "001.log".to_string(),
                last_label: "002.log".to_string(),
            })
        );
        assert_eq!(result.rows[0].thread_name, "busy");
        assert_eq!(result.rows[0].total_count, 3);
        assert_eq!(result.rows[0].cells[0].count, 1);
        assert_eq!(result.rows[0].cells[1].count, 2);
        assert_eq!(
            result.rows[0].cells[0].stack_occurrences[0].snapshot_label,
            "001.log"
        );
        assert_eq!(
            result.rows[0].cells[1].stack_occurrences[1].occurrence_index,
            2
        );
        assert_eq!(result.rows[1].thread_name, "idle");
        assert_eq!(result.rows[1].cells[1].count, 0);
        assert_eq!(result.rows[1].cells[1].state, None);
        assert!(result.rows[1].cells[1].stack_occurrences.is_empty());
    }

    /// 验证线程名过滤使用大小写不敏感的模糊匹配。
    #[test]
    fn thread_filter_matches_thread_name_patterns() {
        let result = analyze_single_snapshot(
            r#""Attach Listener" #1
   java.lang.Thread.State: RUNNABLE
"business-worker" #2
   java.lang.Thread.State: RUNNABLE
"#,
        );
        let filter = JstackThreadFilter::from_rules(&[thread_name_rule("listener")]);

        assert!(filter.matches_row(row_by_name(&result, "Attach Listener")));
        assert!(!filter.matches_row(row_by_name(&result, "business-worker")));
    }

    /// 验证线程名过滤支持 `*` 和 `?` 通配符，并按完整线程名匹配。
    #[test]
    fn thread_filter_matches_thread_name_wildcards() {
        let result = analyze_single_snapshot(
            r#""dasc-jetty-qtp-892335322-126905" #1
   java.lang.Thread.State: RUNNABLE
"dasc-jetty-qtp-892335322-17" #2
   java.lang.Thread.State: RUNNABLE
"business-worker" #3
   java.lang.Thread.State: RUNNABLE
"#,
        );
        let filter = JstackThreadFilter::from_rules(&[thread_name_rule("dasc-jetty-*-??????")]);

        assert!(filter.matches_row(row_by_name(&result, "dasc-jetty-qtp-892335322-126905")));
        assert!(!filter.matches_row(row_by_name(&result, "dasc-jetty-qtp-892335322-17")));
        assert!(!filter.matches_row(row_by_name(&result, "business-worker")));
    }

    /// 验证旧版线程段过滤配置使用空行分隔，并兼容 `||` 分隔和转义换行。
    #[test]
    fn legacy_stack_segment_filter_blocks_split_on_blank_lines() {
        let patterns = legacy_stack_segment_filter_blocks(
            "SocketInputStream.socketRead\n    at java.net.SocketInputStream.read\n\n\nUnsafe.park\\nLockSupport.park",
        )
        .into_iter()
        .map(|block| block.to_lowercase())
        .collect::<Vec<_>>();

        assert_eq!(
            patterns,
            vec![
                "socketinputstream.socketread\n    at java.net.socketinputstream.read",
                "unsafe.park\nlocksupport.park"
            ]
        );

        let legacy_patterns =
            legacy_stack_segment_filter_blocks("Unsafe.park||SocketInputStream\\nread")
                .into_iter()
                .map(|block| block.to_lowercase())
                .collect::<Vec<_>>();
        assert_eq!(
            legacy_patterns,
            vec!["unsafe.park", "socketinputstream\nread"]
        );
    }

    /// 验证标准 jstack 线程块内部的空行不会把同步器段拆成独立过滤条件。
    #[test]
    fn legacy_stack_segment_filter_keeps_thread_internal_blank_lines() {
        let patterns = legacy_stack_segment_filter_blocks(
            "java.lang.Thread.State: RUNNABLE\n    at java.net.SocketInputStream.read(SocketInputStream.java:171)\n\n    Locked ownable synchronizers:\n    - None\n\njava.lang.Thread.State: WAITING\n    at sun.misc.Unsafe.park(Native Method)",
        );

        assert_eq!(patterns.len(), 2);
        assert!(patterns[0].contains("SocketInputStream.read"));
        assert!(patterns[0].contains("Locked ownable synchronizers"));
        assert!(patterns[0].contains("- None"));
        assert!(patterns[1].contains("java.lang.Thread.State: WAITING"));
        assert!(patterns[1].contains("Unsafe.park"));
    }

    /// 验证完整线程段过滤能匹配多行堆栈片段。
    #[test]
    fn thread_filter_matches_stack_segment_patterns() {
        let result = analyze_single_snapshot(
            r#""socket-reader" #1
   java.lang.Thread.State: RUNNABLE
        at java.net.SocketInputStream.socketRead0(Native Method)
        at java.net.SocketInputStream.socketRead(SocketInputStream.java:116)
"business-worker" #2
   java.lang.Thread.State: RUNNABLE
        at app.Business.run(Business.java:10)
"#,
        );
        let filter = JstackThreadFilter::from_rules(&[stack_segment_rule(
            "java.net.SocketInputStream.socketRead0(Native Method)\n        at java.net.SocketInputStream.socketRead",
        )]);
        let socket_occurrence = row_by_name(&result, "socket-reader").cells[0]
            .stack_occurrences
            .first()
            .expect("应存在 socket-reader 堆栈记录");

        assert!(filter.matches_row(row_by_name(&result, "socket-reader")));
        assert!(!filter.matches_row(row_by_name(&result, "business-worker")));
        assert!(
            socket_occurrence
                .normalized_stack_text
                .contains("socketinputstream.socketread0")
        );
    }

    /// 默认 socket 等待段不能让其他快照中的业务执行记录整行消失，且不受输入顺序影响。
    #[test]
    fn stack_filter_preserves_busy_snapshots_in_both_input_orders() {
        let rules =
            crate::config::app_config::LogDisplayConfig::default().jstack_thread_filter_rules;
        let idle_rule_index = rules
            .iter()
            .position(|rule| rule.pattern.contains("threadKeepalive"))
            .expect("默认规则应包含 Resin keepalive 等待段");
        let idle = format!("\"http-worker\" #42\n{}\n", rules[idle_rule_index].pattern);
        let busy = filter_thread_sample("RUNNABLE", "app.Business.execute(Business.java:10)");
        let filter = JstackThreadFilter::from_rules(&rules);
        let active_states = BTreeSet::from([JstackThreadState::Runnable]);

        for texts in [
            [idle.as_str(), busy.as_str()],
            [busy.as_str(), idle.as_str()],
        ] {
            let result = analyze_filter_snapshots(&texts);
            let row = row_by_name(&result, "http-worker");
            assert_eq!(row.total_count, 2, "过滤不能删除原始样本");
            assert!(!filter.matches_row(row), "业务快照存在时必须保留线程行");
            assert_eq!(
                filter.rule_hit_counts(&result.rows, rules.len())[idle_rule_index],
                1,
                "规则命中过该线程，但不代表整行被隐藏"
            );
            for cell in &row.cells {
                let summary = cell.visible_summary(&active_states, Some(&filter));
                assert_eq!(
                    summary.count,
                    usize::from(texts[cell.snapshot_index] == busy)
                );
                assert_eq!(
                    cell.visible_summary(&active_states, None).count,
                    1,
                    "关闭配置过滤应恢复等待样本"
                );
            }
        }
        let idle_only = analyze_filter_snapshots(&[&idle]);
        assert!(filter.matches_row(row_by_name(&idle_only, "http-worker")));
        let busy_only = analyze_filter_snapshots(&[&busy]);
        assert!(!filter.matches_row(row_by_name(&busy_only, "http-worker")));
    }

    /// 不同规则联合覆盖全部样本才隐藏线程；没有该线程的快照既不阻止也不触发隐藏。
    #[test]
    fn stack_filter_requires_nonempty_samples_fully_covered_by_enabled_rules() {
        let accept = filter_thread_sample("RUNNABLE", "app.Idle.accept(Idle.java:1)");
        let park = filter_thread_sample("WAITING", "app.Idle.park(Idle.java:2)");
        let missing = "\"other-worker\" #7\njava.lang.Thread.State: RUNNABLE\nat app.Other.run(Other.java:1)\n";
        let result = analyze_filter_snapshots(&[&accept, missing, &park]);
        let row = row_by_name(&result, "http-worker");
        let rules = [
            stack_segment_rule("app.Idle.accept"),
            stack_segment_rule("app.Idle.park"),
        ];
        let filter = JstackThreadFilter::from_rules(&rules);
        assert!(filter.matches_row(row));
        assert_eq!(
            filter.rule_hit_counts(std::slice::from_ref(row), rules.len()),
            vec![1, 1]
        );
        assert!(!JstackThreadFilter::from_rules(&rules[..1]).matches_row(row));
        assert!(row.cells[1].stack_occurrences.is_empty());

        let mut empty = row.clone();
        empty.cells = vec![row.cells[1].clone()];
        empty.total_count = 0;
        assert!(
            !filter.matches_row(&empty),
            "空样本集合不能因 all 的空真值被隐藏"
        );
        assert_eq!(
            empty.cells[0].visible_summary(
                &BTreeSet::from([JstackThreadState::Runnable]),
                Some(&filter)
            ),
            JstackVisibleCell::default()
        );
    }

    /// 线程名规则始终作用于整行，不应误入单样本堆栈过滤接口。
    #[test]
    fn thread_name_rules_hide_rows_without_matching_stack_occurrences() {
        let result = analyze_single_snapshot(&filter_thread_sample(
            "RUNNABLE",
            "app.Business.run(Business.java:1)",
        ));
        let row = row_by_name(&result, "http-worker");
        let filter = JstackThreadFilter::from_rules(&[thread_name_rule("HTTP-*")]);
        assert!(filter.matches_thread_name("http-worker"));
        assert!(filter.matches_row(row));
        assert!(!filter.matches_stack_occurrence(&row.cells[0].stack_occurrences[0]));
        assert_eq!(
            row.cells[0]
                .visible_summary(
                    &BTreeSet::from([JstackThreadState::Runnable]),
                    Some(&filter)
                )
                .count,
            1,
            "线程名隐藏由行调用方处理，格子只负责状态与堆栈规则"
        );
    }

    /// 同一格子的计数、颜色和预览必须来自过滤后的样本，平票优先级与原聚合器保持一致。
    #[test]
    fn visible_cell_recomputes_count_state_and_original_representative_index() {
        let text = [
            filter_thread_sample("WAITING", "app.Idle.park(Idle.java:1)"),
            filter_thread_sample("WAITING", "app.Idle.park(Idle.java:1)"),
            filter_thread_sample("RUNNABLE", "app.Business.run(Business.java:2)"),
            filter_thread_sample("BLOCKED", "app.Business.lock(Business.java:3)"),
            filter_thread_sample("TIMED_WAITING", "app.Business.await(Business.java:4)"),
            filter_thread_sample("WAITING", "app.Business.join(Business.java:5)"),
        ]
        .concat();
        let result = analyze_single_snapshot(&text);
        let row = row_by_name(&result, "http-worker");
        let cell = &row.cells[0];
        let filter = JstackThreadFilter::from_rules(&[stack_segment_rule("app.Idle.park")]);
        let all_states = BTreeSet::from([
            JstackThreadState::Runnable,
            JstackThreadState::Blocked,
            JstackThreadState::TimedWaiting,
            JstackThreadState::Waiting,
        ]);
        assert_eq!(cell.count, 6);
        assert_eq!(cell.state, Some(JstackThreadState::Waiting));
        assert!(!filter.matches_row(row));
        assert_eq!(
            filter.rule_hit_counts(std::slice::from_ref(row), 1),
            vec![1],
            "同一规则命中多次仍只统计一行"
        );
        assert_eq!(
            cell.visible_summary(&all_states, Some(&filter)),
            JstackVisibleCell {
                count: 4,
                state: Some(JstackThreadState::Blocked),
                representative_occurrence_index: Some(4),
            }
        );
        assert_eq!(
            cell.visible_summary(&all_states, None),
            JstackVisibleCell {
                count: 6,
                state: Some(JstackThreadState::Waiting),
                representative_occurrence_index: Some(1),
            }
        );
        let runnable = BTreeSet::from([JstackThreadState::Runnable]);
        assert_eq!(
            cell.visible_summary(&runnable, Some(&filter)),
            JstackVisibleCell {
                count: 1,
                state: Some(JstackThreadState::Runnable),
                representative_occurrence_index: Some(3),
            }
        );
        assert_eq!(
            cell.visible_occurrences(&all_states, Some(&filter))
                .map(|occurrence| occurrence.occurrence_index)
                .collect::<Vec<_>>(),
            vec![3, 4, 5, 6]
        );
        let waiting = BTreeSet::from([JstackThreadState::Waiting, JstackThreadState::TimedWaiting]);
        assert_eq!(
            cell.visible_summary(&waiting, Some(&filter)).state,
            Some(JstackThreadState::TimedWaiting)
        );
        assert_eq!(
            cell.visible_summary(&BTreeSet::new(), Some(&filter)),
            JstackVisibleCell::default()
        );
    }

    /// 关闭或禁用堆栈规则时保留样本；一个快照内的等待样本不能隐藏业务样本。
    #[test]
    fn disabled_stack_rules_do_not_hide_busy_occurrences_in_the_same_snapshot() {
        let text = [
            filter_thread_sample("RUNNABLE", "app.Idle.accept(Idle.java:1)"),
            filter_thread_sample("RUNNABLE", "app.Business.run(Business.java:1)"),
        ]
        .concat();
        let result = analyze_single_snapshot(&text);
        let row = row_by_name(&result, "http-worker");
        let rules = [
            stack_segment_rule("app.Idle.accept"),
            JstackThreadFilterRule {
                enabled: false,
                ..stack_segment_rule("app.Business.run")
            },
            JstackThreadFilterRule {
                enabled: false,
                ..thread_name_rule("http-worker")
            },
        ];
        let filter = JstackThreadFilter::from_rules(&rules);
        assert!(!filter.matches_row(row));
        assert!(!filter.matches_thread_name("http-worker"));
        assert_eq!(
            filter.rule_hit_counts(&result.rows, rules.len()),
            vec![1, 0, 0]
        );
        let active_states = BTreeSet::from([JstackThreadState::Runnable]);
        assert_eq!(
            row.cells[0].visible_summary(&active_states, Some(&filter)),
            JstackVisibleCell {
                count: 1,
                state: Some(JstackThreadState::Runnable),
                representative_occurrence_index: Some(2),
            }
        );
        let disabled_rules = rules
            .into_iter()
            .map(|mut rule| {
                rule.enabled = false;
                rule
            })
            .collect::<Vec<_>>();
        let disabled = JstackThreadFilter::from_rules(&disabled_rules);
        assert!(!disabled.matches_row(row));
        assert_eq!(
            row.cells[0]
                .visible_summary(&active_states, Some(&disabled))
                .count,
            2
        );
    }

    /// 验证含具体锁地址的线程段规则能匹配锁地址不同的真实堆栈。
    #[test]
    fn stack_segment_filter_normalizes_lock_addresses() {
        let result = analyze_single_snapshot(
            r#""socket-reader" #1
   java.lang.Thread.State: RUNNABLE
        at java.net.SocketInputStream.socketRead0(Native Method)
        - locked <0x00000007bfc3f9f0> (a java.lang.Object)
"business-worker" #2
   java.lang.Thread.State: RUNNABLE
        at app.Business.run(Business.java:10)
"#,
        );
        // 规则从另一个 dump 复制，锁地址与当前堆栈不同；归一化后仍应命中。
        let filter = JstackThreadFilter::from_rules(&[stack_segment_rule(
            "- locked <0x000000069ea415d8> (a java.lang.Object)",
        )]);

        assert!(filter.matches_row(row_by_name(&result, "socket-reader")));
        assert!(!filter.matches_row(row_by_name(&result, "business-worker")));
    }

    /// 验证规则与堆栈的行首空格或 tab 差异不影响线程段匹配。
    #[test]
    fn stack_segment_filter_ignores_line_leading_whitespace() {
        let result = analyze_single_snapshot(
            r#""socket-reader" #1
   java.lang.Thread.State: RUNNABLE
	at java.net.SocketInputStream.socketRead0(Native Method)
	at java.net.SocketInputStream.socketRead(SocketInputStream.java:116)
"#,
        );
        // 规则行首带 8 个空格，真实堆栈行首是 tab；归一化后应互相匹配。
        let spaced_filter = JstackThreadFilter::from_rules(&[stack_segment_rule(
            "java.lang.Thread.State: RUNNABLE\n        at java.net.SocketInputStream.socketRead0(Native Method)\n        at java.net.SocketInputStream.socketRead",
        )]);
        // 规则行首不带缩进，真实堆栈行首带 tab；归一化后也应互相匹配。
        let flat_filter = JstackThreadFilter::from_rules(&[stack_segment_rule(
            "java.lang.Thread.State: RUNNABLE\nat java.net.SocketInputStream.socketRead0(Native Method)\nat java.net.SocketInputStream.socketRead",
        )]);

        assert!(spaced_filter.matches_row(row_by_name(&result, "socket-reader")));
        assert!(flat_filter.matches_row(row_by_name(&result, "socket-reader")));
    }

    /// 验证停用或空白规则不会参与匹配。
    #[test]
    fn from_rules_skips_disabled_and_blank_rules() {
        let result = analyze_single_snapshot(
            r#""Attach Listener" #1
   java.lang.Thread.State: RUNNABLE
"#,
        );
        let filter = JstackThreadFilter::from_rules(&[
            JstackThreadFilterRule {
                enabled: false,
                kind: JstackThreadFilterRuleKind::ThreadName,
                pattern: "attach listener".to_string(),
            },
            JstackThreadFilterRule {
                enabled: true,
                kind: JstackThreadFilterRuleKind::ThreadName,
                pattern: "   ".to_string(),
            },
            JstackThreadFilterRule {
                enabled: true,
                kind: JstackThreadFilterRuleKind::StackSegment,
                pattern: "\n\t\n".to_string(),
            },
        ]);

        assert!(filter.is_empty());
        assert!(!filter.matches_row(row_by_name(&result, "Attach Listener")));
        assert_eq!(filter.rule_hit_counts(&result.rows, 3), vec![0, 0, 0]);
    }

    /// 验证命中统计按配置索引归位，禁用规则位置为 0。
    #[test]
    fn rule_hit_counts_align_with_config_indices() {
        let result = analyze_single_snapshot(
            r#""Attach Listener" #1
   java.lang.Thread.State: RUNNABLE
"worker" #2
   java.lang.Thread.State: RUNNABLE
        at app.Business.run(Business.java:10)
"#,
        );
        let rules = vec![
            thread_name_rule("attach listener"),
            JstackThreadFilterRule {
                enabled: false,
                kind: JstackThreadFilterRuleKind::ThreadName,
                pattern: "worker".to_string(),
            },
            stack_segment_rule("app.Business.run"),
        ];
        let filter = JstackThreadFilter::from_rules(&rules);

        assert_eq!(
            filter.rule_hit_counts(&result.rows, rules.len()),
            vec![1, 0, 1]
        );
        // 该用例每行只有一个样本，命中规则时恰好也会隐藏整行。
        let hit_rows = result
            .rows
            .iter()
            .filter(|row| filter.matches_row(row))
            .count();
        assert_eq!(hit_rows, 2);
    }

    /// 验证已置位的取消标记会让分析立即收敛为取消结果，而不是产出完整矩阵。
    #[test]
    fn analyze_targets_reports_cancellation() {
        let path = isolated_test_file_path("jstack-cancel", "thread.log");
        fs::write(&path, sample_jstack_text()).expect("应能写入 Jstack 测试日志");

        let cancel_token = Arc::new(AtomicBool::new(true));
        let result = analyze_jstack_targets(
            vec![JstackAnalysisTarget {
                source_id: SourceId(1),
                location: SourceLocation::LocalPath(path.clone()),
                label: "thread.log".to_string(),
                path: path.display().to_string(),
            }],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            cancel_token,
        );

        assert!(result.was_cancelled, "取消标记置位后结果必须标记为已取消");
        assert_eq!(result.snapshot_count(), 0, "取消后不应产出快照");
        assert_eq!(result.total_files, 0, "取消发生在展开阶段，不应进入读取");
        assert_eq!(result.log_range, None, "未展开输入时没有日志文件范围");

        let _ = fs::remove_file(path);
    }

    /// 验证通过 LogFileReader 的读取集成路径，并记录失败来源。
    #[test]
    fn analyzes_targets_with_reader_and_skips_failures() {
        let path = isolated_test_file_path("jstack-reader", "thread.log");
        fs::write(&path, sample_jstack_text()).expect("应能写入 Jstack 测试日志");
        let missing_path = path.with_extension("missing");

        let result = analyze_jstack_targets(
            vec![
                JstackAnalysisTarget {
                    source_id: SourceId(1),
                    location: SourceLocation::LocalPath(path.clone()),
                    label: "ok.log".to_string(),
                    path: path.display().to_string(),
                },
                JstackAnalysisTarget {
                    source_id: SourceId(2),
                    location: SourceLocation::LocalPath(missing_path),
                    label: "missing.log".to_string(),
                    path: "missing.log".to_string(),
                },
            ],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );

        assert_eq!(result.total_files, 2);
        assert_eq!(result.snapshot_count(), 1);
        assert_eq!(result.skipped_count(), 1);
        assert_eq!(result.thread_count(), 3);
        assert_eq!(
            result.log_range,
            Some(JstackLogRange {
                first_label: "ok.log".to_string(),
                last_label: "missing.log".to_string(),
            })
        );

        let _ = fs::remove_file(path);
    }

    /// 首文件读取失败、末文件没有线程时，标题范围仍覆盖用户按顺序选择的全部输入。
    #[test]
    fn log_range_keeps_unreadable_first_and_empty_last_targets() {
        let dir = isolated_test_dir("jstack-range-failed-boundaries");
        fs::create_dir_all(&dir).expect("应能创建 Jstack 范围测试目录");
        fs::write(dir.join("m-thread.log"), sample_jstack_text())
            .expect("应能写入有效 Jstack 日志");
        fs::write(dir.join("a-empty.log"), "").expect("应能写入空日志");
        let targets = ["z-missing.log", "m-thread.log", "a-empty.log"]
            .into_iter()
            .enumerate()
            .map(|(index, label)| {
                jstack_file_target(
                    SourceId(index + 1),
                    SourceLocation::LocalPath(dir.join(label)),
                )
                .expect("测试日志路径应包含文件名")
            })
            .collect();

        let result = analyze_jstack_targets(
            targets,
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );

        assert_eq!(result.total_files, 3);
        assert_eq!(result.snapshot_count(), 1);
        assert_eq!(result.snapshots[0].label, "m-thread.log");
        assert_eq!(result.skipped_count(), 2);
        assert_eq!(
            result.log_range,
            Some(JstackLogRange {
                first_label: "z-missing.log".to_string(),
                last_label: "a-empty.log".to_string(),
            })
        );

        fs::remove_dir_all(dir).expect("应能清理 Jstack 范围测试目录");
    }

    /// 没有候选日志的目录不产生范围；候选日志全无效时仍保留稳定的目录首末文件名。
    #[test]
    fn log_range_distinguishes_empty_directory_from_all_invalid_logs() {
        let dir = isolated_test_dir("jstack-range-empty-and-invalid");
        fs::create_dir_all(&dir).expect("应能创建 Jstack 范围测试目录");
        let target = JstackAnalysisTarget {
            source_id: SourceId(1),
            location: SourceLocation::LocalPath(dir.clone()),
            label: "thread-dir".to_string(),
            path: dir.display().to_string(),
        };
        let empty = analyze_jstack_targets(
            vec![target.clone()],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );
        assert_eq!(empty.total_files, 0);
        assert_eq!(empty.log_range, None);

        // 逆序创建，证明范围沿用目录遍历的稳定路径排序而不是文件系统枚举顺序。
        fs::write(dir.join("30-invalid.log"), "INFO 普通日志，没有线程栈")
            .expect("应能写入非 Jstack 日志");
        fs::write(dir.join("10-empty.log"), "").expect("应能写入空日志");
        fs::write(dir.join("00-ignore.bin"), sample_jstack_text()).expect("应能写入非候选文件");
        let invalid = analyze_jstack_targets(
            vec![target],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );
        assert_eq!(invalid.total_files, 2);
        assert_eq!(invalid.snapshot_count(), 0);
        assert_eq!(invalid.skipped_count(), 2);
        assert_eq!(
            invalid.log_range,
            Some(JstackLogRange {
                first_label: "10-empty.log".to_string(),
                last_label: "30-invalid.log".to_string(),
            })
        );

        fs::remove_dir_all(dir).expect("应能清理 Jstack 范围测试目录");
    }

    /// 验证本地目录目标会递归展开为多个 Jstack 快照，非候选文件不会进入统计。
    #[test]
    fn analyzes_local_directory_recursively() {
        let dir = isolated_test_dir("jstack-recursive");
        let nested_dir = dir.join("nested");
        fs::create_dir_all(&nested_dir).expect("应能创建 Jstack 目录测试路径");
        fs::write(dir.join("thread-a.log"), sample_jstack_text()).expect("应能写入 Jstack 日志");
        fs::write(nested_dir.join("thread-b.txt"), sample_jstack_text())
            .expect("应能写入嵌套 Jstack 日志");
        fs::write(dir.join("ignore.dat"), sample_jstack_text()).expect("应能写入非候选文件");

        let result = analyze_jstack_targets(
            vec![JstackAnalysisTarget {
                source_id: SourceId(9),
                location: SourceLocation::LocalPath(dir.clone()),
                label: "thread-dir".to_string(),
                path: dir.display().to_string(),
            }],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );

        assert_eq!(result.total_files, 2);
        assert_eq!(result.snapshot_count(), 2);
        assert_eq!(result.skipped_count(), 0);
        assert_eq!(result.thread_count(), 3);
        assert_eq!(
            result
                .snapshots
                .iter()
                .map(|snapshot| snapshot.label.as_str())
                .collect::<Vec<_>>(),
            vec!["thread-b.txt", "thread-a.log"],
            "目录展开按完整路径排序，范围必须与实际快照列顺序一致"
        );
        assert_eq!(
            result.log_range,
            Some(JstackLogRange {
                first_label: "thread-b.txt".to_string(),
                last_label: "thread-a.log".to_string(),
            })
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// 验证开启跟随符号链接时，目录回环不会导致 Jstack 递归扫描卡死。
    #[cfg(unix)]
    #[test]
    fn jstack_directory_recursion_skips_symlink_cycles() {
        let dir = isolated_test_dir("jstack-symlink-cycle");
        fs::create_dir_all(&dir).expect("应能创建 Jstack 符号链接测试路径");
        fs::write(dir.join("thread-a.log"), sample_jstack_text()).expect("应能写入 Jstack 日志");
        std::os::unix::fs::symlink(&dir, dir.join("loop")).expect("应能创建目录符号链接回环");
        let config = LoaderConfig {
            follow_symlinks: true,
            ..LoaderConfig::default()
        };

        let result = analyze_jstack_targets(
            vec![JstackAnalysisTarget {
                source_id: SourceId(10),
                location: SourceLocation::LocalPath(dir.clone()),
                label: "thread-dir".to_string(),
                path: dir.display().to_string(),
            }],
            "UTF-8".to_string(),
            config,
            test_cancel_token(),
        );

        assert_eq!(result.total_files, 1);
        assert_eq!(result.snapshot_count(), 1);
        assert_eq!(result.skipped_count(), 0);

        let _ = fs::remove_dir_all(dir);
    }

    /// 验证目录递归不再把压缩包当作候选文件；压缩包条目由完整初始化的来源树承接。
    #[test]
    fn jstack_directory_recursion_skips_archive_files() {
        let dir = isolated_test_dir("jstack-archive-skip");
        fs::create_dir_all(&dir).expect("应能创建 Jstack 目录测试路径");
        fs::write(dir.join("thread-a.log"), sample_jstack_text()).expect("应能写入 Jstack 日志");
        fs::write(dir.join("bundle.zip"), b"PK\x03\x04fake").expect("应能写入压缩包占位文件");

        let result = analyze_jstack_targets(
            vec![JstackAnalysisTarget {
                source_id: SourceId(7),
                location: SourceLocation::LocalPath(dir.clone()),
                label: "thread-dir".to_string(),
                path: dir.display().to_string(),
            }],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );

        assert_eq!(result.total_files, 1);
        assert_eq!(result.snapshot_count(), 1);
        assert_eq!(result.skipped_count(), 0);
        assert_eq!(result.thread_count(), 3);

        let _ = fs::remove_dir_all(dir);
    }
}
