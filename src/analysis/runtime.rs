//! 文件职责：实现 Runtime 请求日志解析、聚合统计和读取入口。
//! 创建日期：2026-06-25
//! 修改日期：2026-07-17
//! 作者：Argus 开发团队
//! 主要功能：解析运行期请求耗时日志，按请求地址合并统计并保留请求 SQL 明细。

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use sqlparser::{
    dialect::GenericDialect,
    keywords::Keyword,
    tokenizer::{Token, Tokenizer, Whitespace},
};

use crate::config::LoaderConfig;
use crate::loader::{SourceId, SourceLocation};
use crate::log_io::encoding_detector::decode_log_bytes;

use super::source_input::collect_analysis_files;

mod sql_cache;
use sql_cache::RuntimeSqlCache;

/// Runtime 请求日志慢 SQL 判断比例；SQL 累积耗时超过请求总耗时 90% 即认为该请求慢。
const SLOW_SQL_REQUEST_PERCENT: u64 = 90;
/// Runtime 日志并行解析任务上限，避免大量文件时把磁盘读取线程打满。
const MAX_RUNTIME_PARSE_WORKERS: usize = 8;

/// 分析任务输入目标类型。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RuntimeAnalysisTargetKind {
    /// 单个日志文件，可能来自本地或压缩包条目。
    File,
    /// 本地或 ZIP 目录；后台会递归收集其中的 `.log` 文件。
    Directory,
}

/// Runtime 分析任务输入目标。
#[derive(Clone, Debug)]
pub(crate) struct RuntimeAnalysisTarget {
    /// 来源树节点 ID；目录递归生成的子文件沿用目录 ID 作为任务上下文。
    pub source_id: SourceId,
    /// 来源位置，保留 ZIP 成员的快照及工作路径。
    pub location: SourceLocation,
    /// UI 展示名称。
    pub label: String,
    /// 路径展示文本。
    pub path: String,
    /// 当前目标是文件还是目录。
    pub kind: RuntimeAnalysisTargetKind,
}

/// 单条 SQL 明细记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RuntimeSqlRecord {
    /// SQL 执行总耗时，单位毫秒。
    pub execute_ms: u64,
    /// 获取数据库连接耗时，单位毫秒。
    pub acquire_connection_ms: u64,
    /// 事务提交耗时，单位毫秒。
    pub commit_ms: u64,
    /// 释放连接耗时，单位毫秒。
    pub release_connection_ms: u64,
    /// 解析结果集耗时，单位毫秒。
    pub parse_result_ms: u64,
    /// SQL 原文，可能包含换行。
    pub sql_text: String,
    /// SQL 结构归一化文本，用于频率分析时避免重复解析 SQL 原文。
    pub normalized_sql: String,
}

/// SQL 频率分析行。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuntimeSqlFrequencyAnalysisRow {
    /// 归一化后的 SQL 结构文本。
    pub normalized_sql: String,
    /// 当前结构下所有 SQL 的执行总耗时。
    pub total_execute_ms: u64,
    /// 当前结构命中的 SQL 执行次数。
    pub execute_count: usize,
}

impl RuntimeSqlFrequencyAnalysisRow {
    /// 返回当前 SQL 结构的平均执行耗时。
    pub(crate) fn average_execute_ms(&self) -> f64 {
        if self.execute_count == 0 {
            0.0
        } else {
            self.total_execute_ms as f64 / self.execute_count as f64
        }
    }
}

/// 慢 SQL 归一化聚合行。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuntimeSlowSqlSummaryRow {
    /// 归一化后的 SQL 结构文本。
    pub normalized_sql: String,
    /// 当前结构下所有 SQL 的执行总耗时。
    pub total_execute_ms: u64,
    /// 当前结构命中的 SQL 执行次数。
    pub execute_count: usize,
}

impl RuntimeSlowSqlSummaryRow {
    /// 返回当前 SQL 结构的平均执行耗时。
    pub(crate) fn average_execute_ms(&self) -> f64 {
        if self.execute_count == 0 {
            0.0
        } else {
            self.total_execute_ms as f64 / self.execute_count as f64
        }
    }
}

/// SQL 频率详情行，表示某个 SQL 结构的一次具体执行。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RuntimeSqlFrequencyDetailRow {
    /// 请求记录在结果集中的稳定索引。
    pub request_index: usize,
    /// SQL 记录在当前请求中的稳定索引。
    pub sql_index: usize,
    /// SQL 单次执行耗时。
    pub execute_ms: u64,
}

/// 单个请求日志文件解析后的记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RuntimeRequestRecord {
    /// 记录在 `RuntimeAnalysisResult.requests` 中的稳定索引。
    pub index: usize,
    /// 来源树节点 ID。
    pub source_id: SourceId,
    /// 文件展示名称。
    pub label: String,
    /// 文件路径或虚拟路径。
    pub path: String,
    /// 用户名；文件名中为空时保存为空字符串。
    pub username: String,
    /// 用户名小写副本，用于用户名过滤时避免重复分配字符串。
    pub username_lowercase: String,
    /// 请求地址，已把 `_` 转为 `/`。
    pub request_path: String,
    /// 请求总耗时，单位毫秒。
    pub request_duration_ms: u64,
    /// 请求时间戳，单位毫秒。
    pub request_timestamp_ms: i64,
    /// 本地时区格式化后的请求时间。
    pub request_time_label: String,
    /// socket 耗时，单位毫秒。
    pub socket_duration_ms: u64,
    /// 安全校验耗时，单位毫秒。
    pub security_check_ms: u64,
    /// SQL 明细列表。
    pub sql_records: Vec<RuntimeSqlRecord>,
    /// SQL 执行总耗时累加值，单位毫秒。
    pub sql_total_execute_ms: u64,
    /// 是否为慢 SQL 请求日志。
    pub is_slow_sql_request: bool,
}

/// 按请求地址合并后的总览行。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuntimeRequestSummary {
    /// 请求地址。
    pub request_path: String,
    /// 请求日志数量。
    pub request_count: usize,
    /// 平均请求耗时，单位毫秒。
    pub average_duration_ms: f64,
    /// 慢 SQL 请求日志数量。
    pub slow_request_count: usize,
    /// 慢 SQL 请求比例，范围 0.0..=1.0。
    pub slow_sql_ratio: f64,
    /// 当前请求地址下的请求记录索引列表。
    pub request_indices: Arc<Vec<usize>>,
}

/// 被跳过或读取失败的 Runtime 日志。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RuntimeSkippedFile {
    /// 来源树节点 ID。
    pub source_id: SourceId,
    /// 文件展示名称。
    pub label: String,
    /// 跳过原因。
    pub reason: String,
}

/// Runtime 分析结果，供 UI 三层表格直接读取。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuntimeAnalysisResult {
    /// 所有成功解析的请求记录。
    pub requests: Vec<RuntimeRequestRecord>,
    /// 按请求地址合并后的总览行。
    pub summaries: Vec<RuntimeRequestSummary>,
    /// 请求路径到总览行的稳定索引，避免 UI 在每次渲染时遍历全部分组。
    pub summary_indices_by_path: HashMap<String, usize>,
    /// 跳过或读取失败的文件。
    pub skipped_files: Vec<RuntimeSkippedFile>,
    /// 本次实际尝试解析的 `.log` 文件数量。
    pub total_files: usize,
    /// SQL 明细总数。
    pub total_sql_records: usize,
    /// 是否因用户取消而提前结束；为 true 时上面的统计只覆盖取消前已完成的文件。
    pub was_cancelled: bool,
}

/// Runtime 分析过滤输入快照，保存用户在过滤栏中输入的原始文本。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeAnalysisFilterSnapshot {
    /// 任意关键字过滤输入原文。
    pub keyword: String,
    /// 用户名过滤输入原文。
    pub username: String,
    /// 开始时间过滤输入原文。
    pub start_time: String,
    /// 结束时间过滤输入原文。
    pub end_time: String,
}

/// Runtime 分析过滤条件，解析一次后供后台缓存和 UI 回退路径复用。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeAnalysisFilterCriteria {
    /// 关键字小写文本，空字符串表示不启用。
    pub keyword: String,
    /// 用户名过滤关键字列表，空列表表示不启用。
    pub usernames: Vec<String>,
    /// 开始时间戳，单位毫秒。
    pub start_timestamp_ms: Option<i64>,
    /// 结束时间戳，单位毫秒。
    pub end_timestamp_ms: Option<i64>,
}

impl RuntimeAnalysisFilterCriteria {
    /// 返回是否配置了任意有效过滤条件。
    pub(crate) fn is_active(&self) -> bool {
        !self.keyword.is_empty()
            || !self.usernames.is_empty()
            || self.start_timestamp_ms.is_some()
            || self.end_timestamp_ms.is_some()
    }

    /// 判断关键字是否为空或命中普通文本；只用于少量汇总字段的回退匹配。
    pub(crate) fn keyword_matches_text(&self, text: &str) -> bool {
        self.keyword.is_empty() || text.to_lowercase().contains(&self.keyword)
    }
}

/// Runtime 过滤后的统一行缓存，供统计、SQL 频率和慢 SQL 三种结果类型共享。
#[derive(Clone, Debug)]
pub(crate) struct RuntimeAnalysisFilterRows {
    /// 生成缓存时使用的过滤输入快照。
    pub filter: RuntimeAnalysisFilterSnapshot,
    /// 当前过滤条件下的统计总览行。
    pub summaries: Arc<Vec<RuntimeRequestSummary>>,
    /// 过滤后的请求路径索引，与当前 summaries 顺序保持一致。
    pub summary_indices_by_path: Arc<HashMap<String, usize>>,
    /// 当前过滤条件下每个请求可见的 SQL 索引列表。
    pub sql_indices_by_request: Arc<HashMap<usize, Vec<usize>>>,
}

/// 同一筛选条件下共享一次分组扫描的两种 SQL 视图结果。
#[derive(Clone, Debug)]
pub(crate) struct RuntimeSqlAnalysisRows {
    /// 按执行频次排序的 SQL 聚合。
    pub frequency: Arc<Vec<RuntimeSqlFrequencyAnalysisRow>>,
    /// 按平均耗时排序的同一批 SQL 聚合。
    pub slow: Arc<Vec<RuntimeSlowSqlSummaryRow>>,
}

impl RuntimeAnalysisResult {
    /// 返回成功解析的请求日志数量。
    pub(crate) fn request_count(&self) -> usize {
        self.requests.len()
    }

    /// 返回合并后的请求地址数量。
    pub(crate) fn summary_count(&self) -> usize {
        self.summaries.len()
    }

    /// 返回跳过文件数量。
    pub(crate) fn skipped_count(&self) -> usize {
        self.skipped_files.len()
    }
}

/// 从多个来源读取并分析 Runtime 请求日志。
///
/// 参数说明：
/// - `targets`：按来源树顺序排列的分析目标。
/// - `default_encoding`：日志读取兜底编码。
/// - `loader_config`：日志加载配置，目录递归会尊重符号链接策略。
/// - `cancel_token`：取消标记；置位后已展开的目标不再派发解析任务。
///
/// 返回值：可直接供 Runtime 分析页渲染的聚合结果，`was_cancelled` 标记是否被用户取消。
pub(crate) fn analyze_runtime_targets(
    targets: Vec<RuntimeAnalysisTarget>,
    default_encoding: String,
    loader_config: LoaderConfig,
    cancel_token: Arc<AtomicBool>,
) -> RuntimeAnalysisResult {
    let mut file_targets = Vec::new();
    let mut skipped_files = Vec::new();
    let mut was_cancelled = false;

    for target in targets {
        // 目录展开可能递归大量文件；取消后不再继续展开剩余目标。
        if cancel_token.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }
        match expand_runtime_target(target, &loader_config, &cancel_token) {
            Ok(None) => {
                was_cancelled = true;
                break;
            }
            Ok(Some(mut expanded)) => file_targets.append(&mut expanded),
            Err((source_id, label, reason)) => skipped_files.push(RuntimeSkippedFile {
                source_id,
                label,
                reason,
            }),
        }
    }

    let total_files = file_targets.len();
    let parsed_files = if was_cancelled {
        Vec::new()
    } else {
        read_runtime_requests_parallel(file_targets, &default_encoding, &cancel_token)
    };
    if cancel_token.load(Ordering::Relaxed) {
        was_cancelled = true;
    }
    let mut requests = Vec::new();
    for parsed_file in parsed_files {
        match parsed_file {
            Ok(mut request) => {
                request.index = requests.len();
                requests.push(request);
            }
            Err(skipped_file) => skipped_files.push(skipped_file),
        }
    }

    build_runtime_analysis_result(requests, skipped_files, total_files, was_cancelled)
}

/// 解析单个 Runtime 日志文件文本。
///
/// 参数说明：
/// - `source_id`：来源树节点 ID。
/// - `label`：文件展示名称，必须符合 Runtime 文件命名约定。
/// - `path`：文件路径或虚拟路径。
/// - `text`：文件内容。
///
/// 返回值：单个请求日志记录，索引由上层聚合时写入。
#[cfg(test)]
pub(crate) fn parse_runtime_request_text(
    source_id: SourceId,
    label: impl Into<String>,
    path: impl Into<String>,
    text: &str,
) -> Result<RuntimeRequestRecord> {
    let label = label.into();
    let path = path.into();
    let metadata = parse_runtime_file_name(&label)?;
    let sql_records = parse_runtime_sql_records(text)?;
    Ok(build_request_record(
        0,
        source_id,
        label,
        path,
        metadata,
        sql_records,
    ))
}

/// 由请求记录构建总览聚合结果。
pub(crate) fn build_runtime_analysis_result(
    requests: Vec<RuntimeRequestRecord>,
    skipped_files: Vec<RuntimeSkippedFile>,
    total_files: usize,
    was_cancelled: bool,
) -> RuntimeAnalysisResult {
    let mut grouped = HashMap::<&str, (Vec<usize>, u64, usize)>::new();
    let mut total_sql_records = 0;
    for request in &requests {
        total_sql_records += request.sql_records.len();
        let (indices, total_duration, slow_request_count) =
            grouped.entry(request.request_path.as_str()).or_default();
        indices.push(request.index);
        *total_duration += request.request_duration_ms;
        *slow_request_count += usize::from(request.is_slow_sql_request);
    }
    let mut summaries = grouped
        .into_iter()
        .map(
            |(request_path, (request_indices, total_duration, slow_request_count))| {
                let request_count = request_indices.len();
                RuntimeRequestSummary {
                    request_path: request_path.to_string(),
                    request_count,
                    average_duration_ms: total_duration as f64 / request_count as f64,
                    slow_request_count,
                    slow_sql_ratio: slow_request_count as f64 / request_count as f64,
                    request_indices: Arc::new(request_indices),
                }
            },
        )
        .collect::<Vec<_>>();

    summaries.sort_by(|left, right| {
        right
            .request_count
            .cmp(&left.request_count)
            .then_with(|| left.request_path.cmp(&right.request_path))
    });

    let summary_indices_by_path = runtime_summary_indices_by_path(&summaries);
    RuntimeAnalysisResult {
        requests,
        summaries,
        summary_indices_by_path,
        skipped_files,
        total_files,
        total_sql_records,
        was_cancelled,
    }
}

/// 缓存与总览顺序对应的路径索引；结果重建时同步生成，不能复用旧排序下的索引。
fn runtime_summary_indices_by_path(summaries: &[RuntimeRequestSummary]) -> HashMap<String, usize> {
    summaries
        .iter()
        .enumerate()
        .map(|(index, summary)| (summary.request_path.clone(), index))
        .collect()
}

/// 一次扫描构建频率与慢 SQL 两种视图；已有过滤缓存时只遍历缓存中的 SQL 索引。
///
/// `filtered_rows` 必须属于同一个 `result`；仅过滤快照一致时才复用，否则重新计算。
/// 取消会返回 `None`，调用方不能把它作为空结果覆盖当前页面。
pub(crate) fn build_runtime_sql_analysis_rows<'a>(
    result: &'a RuntimeAnalysisResult,
    filter: &RuntimeAnalysisFilterSnapshot,
    filtered_rows: Option<&RuntimeAnalysisFilterRows>,
    cancel_token: &AtomicBool,
) -> Option<RuntimeSqlAnalysisRows> {
    if cancel_token.load(Ordering::Relaxed) {
        return None;
    }
    let criteria = parse_runtime_analysis_filter_criteria(filter);
    let computed_rows;
    let filtered_rows = if criteria.is_active() {
        match filtered_rows.filter(|rows| &rows.filter == filter) {
            Some(rows) => Some(rows),
            None => {
                computed_rows =
                    build_runtime_analysis_filter_rows(result, filter.clone(), cancel_token)?;
                Some(&computed_rows)
            }
        }
    } else {
        None
    };

    // 使用结果中的字符串引用作为 key，每个结构只在生成两个展示结果时分配名称。
    let mut grouped = HashMap::<&str, (u64, usize)>::new();
    let mut add_sql = |sql: &'a RuntimeSqlRecord| {
        let totals = grouped.entry(sql.normalized_sql.as_str()).or_default();
        totals.0 = totals.0.saturating_add(sql.execute_ms);
        totals.1 = totals.1.saturating_add(1);
    };
    if let Some(rows) = filtered_rows {
        for (request_index, sql_indices) in rows.sql_indices_by_request.iter() {
            if cancel_token.load(Ordering::Relaxed) {
                return None;
            }
            let request = &result.requests[*request_index];
            for sql_index in sql_indices {
                if cancel_token.load(Ordering::Relaxed) {
                    return None;
                }
                add_sql(&request.sql_records[*sql_index]);
            }
        }
    } else {
        for request in &result.requests {
            if cancel_token.load(Ordering::Relaxed) {
                return None;
            }
            for sql in &request.sql_records {
                if cancel_token.load(Ordering::Relaxed) {
                    return None;
                }
                add_sql(sql);
            }
        }
    }

    let mut frequency = Vec::with_capacity(grouped.len());
    let mut slow = Vec::with_capacity(grouped.len());
    for (normalized_sql, (total_execute_ms, execute_count)) in grouped {
        if cancel_token.load(Ordering::Relaxed) {
            return None;
        }
        frequency.push(RuntimeSqlFrequencyAnalysisRow {
            normalized_sql: normalized_sql.to_string(),
            total_execute_ms,
            execute_count,
        });
        slow.push(RuntimeSlowSqlSummaryRow {
            normalized_sql: normalized_sql.to_string(),
            total_execute_ms,
            execute_count,
        });
    }
    sort_runtime_sql_frequency_rows(&mut frequency);
    if cancel_token.load(Ordering::Relaxed) {
        return None;
    }
    sort_runtime_slow_sql_summary_rows(&mut slow);
    if cancel_token.load(Ordering::Relaxed) {
        return None;
    }
    Some(RuntimeSqlAnalysisRows {
        frequency: Arc::new(frequency),
        slow: Arc::new(slow),
    })
}

/// 测试入口复用共享聚合，避免测试视图各自保留一套生产扫描实现。
#[cfg(test)]
pub(crate) fn build_runtime_sql_frequency_rows_for_filter(
    result: &RuntimeAnalysisResult,
    filter: &RuntimeAnalysisFilterSnapshot,
) -> Vec<RuntimeSqlFrequencyAnalysisRow> {
    let rows = build_runtime_sql_analysis_rows(result, filter, None, &AtomicBool::new(false))
        .expect("未取消的测试聚合应成功");
    Arc::try_unwrap(rows.frequency).expect("测试聚合结果应只有一个持有者")
}

/// 测试入口复用共享聚合的慢 SQL 排序结果。
#[cfg(test)]
pub(crate) fn build_runtime_slow_sql_rows_for_filter(
    result: &RuntimeAnalysisResult,
    filter: &RuntimeAnalysisFilterSnapshot,
) -> Vec<RuntimeSlowSqlSummaryRow> {
    let rows = build_runtime_sql_analysis_rows(result, filter, None, &AtomicBool::new(false))
        .expect("未取消的测试聚合应成功");
    Arc::try_unwrap(rows.slow).expect("测试聚合结果应只有一个持有者")
}

/// 根据原始过滤输入构造可执行的 Runtime 过滤条件。
pub(crate) fn parse_runtime_analysis_filter_criteria(
    filter: &RuntimeAnalysisFilterSnapshot,
) -> RuntimeAnalysisFilterCriteria {
    RuntimeAnalysisFilterCriteria {
        keyword: filter.keyword.trim().to_lowercase(),
        usernames: parse_runtime_username_filters(&filter.username),
        start_timestamp_ms: parse_runtime_filter_time_value(&filter.start_time, false),
        end_timestamp_ms: parse_runtime_filter_time_value(&filter.end_time, true),
    }
}

/// 解析用户名过滤输入，支持英文逗号和中文逗号分隔多个模糊匹配关键字。
pub(crate) fn parse_runtime_username_filters(raw: &str) -> Vec<String> {
    raw.split([',', '，'])
        .map(|part| part.trim().to_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

/// 解析 Runtime 时间过滤输入；支持毫秒时间戳和常见本地时间格式。
pub(crate) fn parse_runtime_filter_time_value(raw: &str, is_end: bool) -> Option<i64> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(timestamp_ms) = value.parse::<i64>() {
        return Some(timestamp_ms);
    }

    for format in [
        "%Y-%m-%d %H:%M:%S%.3f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(datetime) = NaiveDateTime::parse_from_str(value, format)
            && let Some(local_datetime) = Local.from_local_datetime(&datetime).single()
        {
            return Some(local_datetime.timestamp_millis());
        }
    }

    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let datetime = if is_end {
            date.and_hms_milli_opt(23, 59, 59, 999)
        } else {
            date.and_hms_milli_opt(0, 0, 0, 0)
        }?;
        return Local
            .from_local_datetime(&datetime)
            .single()
            .map(|datetime| datetime.timestamp_millis());
    }

    None
}

/// 在后台一次匹配请求与 SQL 字段，构建三类结果共享的过滤缓存。
///
/// 汇总字段命中关键字仍保留整组请求，但 SQL 明细只保留自身或所属请求命中的记录。
/// 取消返回 `None`，避免发布只计算了一部分的结果。
pub(crate) fn build_runtime_analysis_filter_rows(
    result: &RuntimeAnalysisResult,
    filter: RuntimeAnalysisFilterSnapshot,
    cancel_token: &AtomicBool,
) -> Option<RuntimeAnalysisFilterRows> {
    if cancel_token.load(Ordering::Relaxed) {
        return None;
    }
    let criteria = parse_runtime_analysis_filter_criteria(&filter);
    let mut cross_matches = vec![false; result.requests.len()];
    let mut keyword_matches = vec![false; result.requests.len()];
    let mut sql_indices_by_request = HashMap::<usize, Vec<usize>>::new();

    for (request_index, request) in result.requests.iter().enumerate() {
        if cancel_token.load(Ordering::Relaxed) {
            return None;
        }
        if !runtime_request_matches_cross_filters(request, &criteria) {
            continue;
        }
        cross_matches[request_index] = true;
        let request_matches =
            criteria.keyword.is_empty() || runtime_request_fields_match_keyword(request, &criteria);
        let mut visible_sql_indices = Vec::new();
        for (sql_index, sql) in request.sql_records.iter().enumerate() {
            if cancel_token.load(Ordering::Relaxed) {
                return None;
            }
            if request_matches || runtime_sql_fields_match_keyword(sql, &criteria) {
                visible_sql_indices.push(sql_index);
            }
        }
        keyword_matches[request_index] = request_matches || !visible_sql_indices.is_empty();
        if !visible_sql_indices.is_empty() {
            sql_indices_by_request.insert(request_index, visible_sql_indices);
        }
    }

    let mut summaries = Vec::new();
    for summary in &result.summaries {
        if cancel_token.load(Ordering::Relaxed) {
            return None;
        }
        let mut cross_indices = Vec::new();
        for index in summary.request_indices.iter().copied() {
            if cancel_token.load(Ordering::Relaxed) {
                return None;
            }
            if cross_matches[index] {
                cross_indices.push(index);
            }
        }
        let cross_summary = if cross_indices.len() == summary.request_indices.len() {
            // 原分组全部通过交叉条件时直接共享索引和统计，避免大分组再次复制或累加。
            Some(summary.clone())
        } else {
            build_runtime_summary_from_indices(
                result,
                &summary.request_path,
                cross_indices,
                Some(cancel_token),
            )
        };
        let Some(cross_summary) = cross_summary else {
            continue;
        };
        if criteria.keyword.is_empty()
            || runtime_summary_fields_match_keyword(&cross_summary, &criteria)
        {
            summaries.push(cross_summary);
        } else {
            let mut indices = Vec::new();
            for index in cross_summary.request_indices.iter().copied() {
                if cancel_token.load(Ordering::Relaxed) {
                    return None;
                }
                if keyword_matches[index] {
                    indices.push(index);
                }
            }
            if let Some(filtered) = build_runtime_summary_from_indices(
                result,
                &summary.request_path,
                indices,
                Some(cancel_token),
            ) {
                summaries.push(filtered);
            }
        }
    }
    if cancel_token.load(Ordering::Relaxed) {
        return None;
    }
    let summary_indices_by_path = runtime_summary_indices_by_path(&summaries);
    if cancel_token.load(Ordering::Relaxed) {
        return None;
    }
    Some(RuntimeAnalysisFilterRows {
        filter,
        summaries: Arc::new(summaries),
        summary_indices_by_path: Arc::new(summary_indices_by_path),
        sql_indices_by_request: Arc::new(sql_indices_by_request),
    })
}

/// 按执行次数、平均耗时和 SQL 文本稳定排序 SQL 频率分析结果。
pub(crate) fn sort_runtime_sql_frequency_rows(rows: &mut [RuntimeSqlFrequencyAnalysisRow]) {
    rows.sort_by(|left, right| {
        right
            .execute_count
            .cmp(&left.execute_count)
            .then_with(|| {
                right
                    .average_execute_ms()
                    .partial_cmp(&left.average_execute_ms())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.normalized_sql.cmp(&right.normalized_sql))
    });
}

/// 按平均执行耗时、执行次数和 SQL 文本稳定排序慢 SQL 聚合结果。
pub(crate) fn sort_runtime_slow_sql_summary_rows(rows: &mut [RuntimeSlowSqlSummaryRow]) {
    rows.sort_by(|left, right| {
        right
            .average_execute_ms()
            .partial_cmp(&left.average_execute_ms())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right.execute_count.cmp(&left.execute_count))
            .then_with(|| left.normalized_sql.cmp(&right.normalized_sql))
    });
}

/// 按执行耗时和原始位置稳定排序 SQL 频率详情结果。
pub(crate) fn sort_runtime_sql_frequency_detail_rows(rows: &mut [RuntimeSqlFrequencyDetailRow]) {
    rows.sort_by(|left, right| {
        right
            .execute_ms
            .cmp(&left.execute_ms)
            .then_with(|| left.request_index.cmp(&right.request_index))
            .then_with(|| left.sql_index.cmp(&right.sql_index))
    });
}

/// 判断请求是否命中用户名和时间区间过滤。
pub(crate) fn runtime_request_matches_cross_filters(
    request: &RuntimeRequestRecord,
    criteria: &RuntimeAnalysisFilterCriteria,
) -> bool {
    if !criteria.usernames.is_empty()
        && !criteria
            .usernames
            .iter()
            .any(|username| request.username_lowercase.contains(username))
    {
        return false;
    }
    if let Some(start_timestamp_ms) = criteria.start_timestamp_ms
        && request.request_timestamp_ms < start_timestamp_ms
    {
        return false;
    }
    if let Some(end_timestamp_ms) = criteria.end_timestamp_ms
        && request.request_timestamp_ms > end_timestamp_ms
    {
        return false;
    }
    true
}

/// 测试对照：沿用逐层请求匹配规则，校验单遍过滤的语义一致性。
#[cfg(test)]
fn runtime_request_matches_keyword(
    request: &RuntimeRequestRecord,
    criteria: &RuntimeAnalysisFilterCriteria,
) -> bool {
    if criteria.keyword.is_empty() {
        return true;
    }

    runtime_request_fields_match_keyword(request, criteria)
        || request
            .sql_records
            .iter()
            .any(|sql| runtime_sql_matches_keyword(request, sql, criteria))
}

/// 测试对照：独立逐条匹配 SQL，验证正式缓存的可见索引没有改变。
#[cfg(test)]
fn runtime_sql_matches_keyword(
    request: &RuntimeRequestRecord,
    sql: &RuntimeSqlRecord,
    criteria: &RuntimeAnalysisFilterCriteria,
) -> bool {
    if criteria.keyword.is_empty() {
        return true;
    }

    runtime_request_fields_match_keyword(request, criteria)
        || runtime_sql_fields_match_keyword(sql, criteria)
}

/// 判断请求字段是否命中关键字；仅在实际过滤时临时拼接，避免解析阶段预计算。
fn runtime_request_fields_match_keyword(
    request: &RuntimeRequestRecord,
    criteria: &RuntimeAnalysisFilterCriteria,
) -> bool {
    let request_text = format!(
        "{} {} {} {} {} {} {} {}",
        request.request_time_label,
        request.username,
        format_duration_for_search(request.request_duration_ms),
        request.request_path,
        request.label,
        request.path,
        format_duration_for_search(request.socket_duration_ms),
        format_duration_for_search(request.security_check_ms)
    );
    criteria.keyword_matches_text(&request_text)
}

/// 判断 SQL 字段是否命中关键字；仅在实际过滤时临时拼接，减少初次解析成本。
fn runtime_sql_fields_match_keyword(
    sql: &RuntimeSqlRecord,
    criteria: &RuntimeAnalysisFilterCriteria,
) -> bool {
    let sql_text = format!(
        "{} {} {} {} {} {} {}",
        format_duration_for_search(sql.execute_ms),
        format_duration_for_search(sql.acquire_connection_ms),
        format_duration_for_search(sql.commit_ms),
        format_duration_for_search(sql.release_connection_ms),
        format_duration_for_search(sql.parse_result_ms),
        sql.sql_text,
        sql.normalized_sql
    );
    criteria.keyword_matches_text(&sql_text)
}

/// 测试对照：保留逐层汇总匹配规则，仅用来验证单遍过滤结果。
#[cfg(test)]
fn filtered_runtime_summary_from_indices(
    result: &RuntimeAnalysisResult,
    summary: &RuntimeRequestSummary,
    criteria: &RuntimeAnalysisFilterCriteria,
    apply_keyword: bool,
) -> Option<RuntimeRequestSummary> {
    let mut request_indices = summary
        .request_indices
        .iter()
        .copied()
        .filter(|index| {
            result
                .requests
                .get(*index)
                .is_some_and(|request| runtime_request_matches_cross_filters(request, criteria))
        })
        .collect::<Vec<_>>();

    // 关键字过滤会影响聚合统计本身，而不是只决定总览行是否显示。
    if apply_keyword && !criteria.keyword.is_empty() {
        let cross_filtered_summary = build_runtime_summary_from_indices(
            result,
            &summary.request_path,
            request_indices.clone(),
            None,
        )?;
        if !runtime_summary_fields_match_keyword(&cross_filtered_summary, criteria) {
            request_indices.retain(|index| {
                result
                    .requests
                    .get(*index)
                    .is_some_and(|request| runtime_request_matches_keyword(request, criteria))
            });
        }
    }

    build_runtime_summary_from_indices(result, &summary.request_path, request_indices, None)
}

/// 根据请求索引重新计算 Runtime 聚合行统计。
fn build_runtime_summary_from_indices(
    result: &RuntimeAnalysisResult,
    request_path: &str,
    request_indices: Vec<usize>,
    cancel_token: Option<&AtomicBool>,
) -> Option<RuntimeRequestSummary> {
    if request_indices.is_empty() {
        return None;
    }

    let request_count = request_indices.len();
    let mut total_duration = 0_u64;
    let mut slow_request_count = 0;
    for index in &request_indices {
        if cancel_token.is_some_and(|token| token.load(Ordering::Relaxed)) {
            return None;
        }
        if let Some(request) = result.requests.get(*index) {
            total_duration += request.request_duration_ms;
            slow_request_count += usize::from(request.is_slow_sql_request);
        }
    }
    let average_duration_ms = total_duration as f64 / request_count as f64;
    let slow_sql_ratio = slow_request_count as f64 / request_count as f64;

    Some(RuntimeRequestSummary {
        request_path: request_path.to_string(),
        request_count,
        average_duration_ms,
        slow_request_count,
        slow_sql_ratio,
        request_indices: Arc::new(request_indices),
    })
}

/// 判断总览行自身可见字段是否命中关键字。
fn runtime_summary_fields_match_keyword(
    summary: &RuntimeRequestSummary,
    criteria: &RuntimeAnalysisFilterCriteria,
) -> bool {
    let summary_text = format!(
        "{} {} {} {}",
        summary.request_count,
        summary.request_path,
        format_average_duration_for_search(summary.average_duration_ms),
        format_ratio_for_search(summary.slow_sql_ratio)
    );
    criteria.keyword_matches_text(&summary_text)
}

/// 格式化整数毫秒耗时，供过滤搜索文本保持与 UI 展示一致。
fn format_duration_for_search(duration_ms: u64) -> String {
    format!("{duration_ms} ms")
}

/// 格式化平均耗时，供过滤搜索文本保持与 UI 展示一致。
fn format_average_duration_for_search(duration_ms: f64) -> String {
    format!("{duration_ms:.1} ms")
}

/// 格式化比例，供过滤搜索文本保持与 UI 展示一致。
fn format_ratio_for_search(ratio: f64) -> String {
    format!("{:.1}%", ratio * 100.0)
}

/// 将 SQL 归一化为结构模板，用于频率分析时消除常见参数值差异。
///
/// 参数说明：
/// - `sql`：Runtime 日志中记录的 SQL 原文。
///
/// 返回值：大小写和空白稳定、常见字面量替换为 `?` 的 SQL 结构文本；引号或词法不完整时返回错误。
pub(crate) fn normalize_runtime_sql_structure(sql: &str) -> Result<String> {
    // 保留标识符的原始引号转义，避免不同列名、表名或运算符被错误合并。
    let tokens = Tokenizer::new(&GenericDialect {}, sql)
        .with_unescape(false)
        .tokenize()
        .context("SQL 结构归一化失败")?
        .into_iter()
        .filter(|token| match token {
            // 优化器提示和可执行版本注释会影响计划，不能与普通注释一样丢弃。
            Token::Whitespace(Whitespace::MultiLineComment(comment))
                if comment.starts_with('+') || comment.starts_with('!') =>
            {
                true
            }
            Token::Whitespace(_) | Token::EOF => false,
            _ => true,
        })
        .collect::<Vec<_>>();
    let mut normalized = Vec::with_capacity(tokens.len());
    for (index, token) in tokens.iter().enumerate() {
        // 一元符号属于数字参数，二元加减属于 SQL 结构；空白不参与该判定。
        if matches!(token, Token::Plus | Token::Minus)
            && matches!(tokens.get(index + 1), Some(Token::Number(..)))
            && runtime_sql_expects_operand(index.checked_sub(1).map(|previous| &tokens[previous]))
        {
            continue;
        }
        normalized.push(match token {
            Token::Word(word) if word.quote_style.is_none() => match word.keyword {
                Keyword::TRUE | Keyword::FALSE | Keyword::NULL => "?".to_string(),
                _ => word.value.to_lowercase(),
            },
            Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::TripleSingleQuotedString(_)
            | Token::TripleDoubleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_)
            | Token::TripleSingleQuotedByteStringLiteral(_)
            | Token::TripleDoubleQuotedByteStringLiteral(_)
            | Token::SingleQuotedRawStringLiteral(_)
            | Token::DoubleQuotedRawStringLiteral(_)
            | Token::TripleSingleQuotedRawStringLiteral(_)
            | Token::TripleDoubleQuotedRawStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::QuoteDelimitedStringLiteral(_)
            | Token::NationalQuoteDelimitedStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_) => "?".to_string(),
            _ => token.to_string(),
        });
    }
    Ok(format_runtime_sql_tokens(&collapse_runtime_sql_in_lists(
        &normalized,
    )))
}

/// 判断当前位置是否只能接收表达式操作数；其后的符号可视为数字字面量的一部分。
fn runtime_sql_expects_operand(previous: Option<&Token>) -> bool {
    match previous {
        None => true,
        Some(Token::Word(word)) if word.quote_style.is_none() => matches!(
            word.keyword,
            Keyword::SELECT
                | Keyword::WHERE
                | Keyword::HAVING
                | Keyword::AND
                | Keyword::OR
                | Keyword::NOT
                | Keyword::WHEN
                | Keyword::THEN
                | Keyword::ELSE
                | Keyword::BETWEEN
                | Keyword::VALUES
                | Keyword::RETURNING
                | Keyword::LIMIT
                | Keyword::OFFSET
        ),
        Some(
            Token::LParen
            | Token::Comma
            | Token::Eq
            | Token::DoubleEq
            | Token::Neq
            | Token::Lt
            | Token::Gt
            | Token::LtEq
            | Token::GtEq
            | Token::Spaceship
            | Token::Plus
            | Token::Minus
            | Token::Mul
            | Token::Div
            | Token::Mod
            | Token::StringConcat
            | Token::Ampersand
            | Token::Pipe
            | Token::Caret
            | Token::Assignment,
        ) => true,
        _ => false,
    }
}

/// 将 `in (?, ?, ?)` 一类参数列表折叠成 `in (?)`，避免列表长度影响频率聚合。
fn collapse_runtime_sql_in_lists(tokens: &[String]) -> Vec<&str> {
    let mut collapsed = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index] == "in"
            && tokens.get(index + 1).is_some_and(|token| token == "(")
            && tokens.get(index + 2).is_some_and(|token| token == "?")
        {
            let mut cursor = index + 3;
            let mut is_parameter_list = true;
            while tokens.get(cursor).is_some_and(|token| token == ",") {
                if tokens.get(cursor + 1).is_some_and(|token| token == "?") {
                    cursor += 2;
                } else {
                    is_parameter_list = false;
                    break;
                }
            }
            if is_parameter_list && tokens.get(cursor).is_some_and(|token| token == ")") {
                collapsed.extend(["in", "(", "?", ")"]);
                index = cursor + 1;
                continue;
            }
        }
        collapsed.push(tokens[index].as_str());
        index += 1;
    }
    collapsed
}

/// 将归一化 token 格式化为稳定单行文本。
fn format_runtime_sql_tokens(tokens: &[&str]) -> String {
    let mut output = String::new();
    let mut previous: Option<&str> = None;
    for &token in tokens {
        if token == "," || token == ")" || token == ";" {
            while output.ends_with(' ') {
                output.pop();
            }
            output.push_str(token);
            if token == "," {
                output.push(' ');
            }
        } else if token == "(" {
            if !output.is_empty()
                && !output.ends_with(' ')
                && previous.is_some_and(|previous| previous != "(")
            {
                output.push(' ');
            }
            output.push('(');
        } else {
            if !output.is_empty() && !output.ends_with(' ') && previous != Some("(") {
                output.push(' ');
            }
            output.push_str(token);
        }
        previous = Some(token);
    }
    let leading_whitespace = output.len() - output.trim_start().len();
    output.drain(..leading_whitespace);
    output.truncate(output.trim_end().len());
    output
}

/// 展开分析目标；目录会递归转换成多个文件目标。
fn expand_runtime_target(
    target: RuntimeAnalysisTarget,
    loader_config: &LoaderConfig,
    cancel_token: &AtomicBool,
) -> std::result::Result<Option<Vec<RuntimeAnalysisTarget>>, (SourceId, String, String)> {
    match target.kind {
        RuntimeAnalysisTargetKind::File => Ok(Some(vec![target])),
        RuntimeAnalysisTargetKind::Directory => collect_runtime_log_files(
            target.source_id,
            &target.location,
            loader_config,
            cancel_token,
        )
        .map_err(|error| {
            (
                target.source_id,
                target.label.clone(),
                format!("读取 Runtime 目录失败：{error}"),
            )
        }),
    }
}

/// 按路径顺序收集 `.log` 候选，等文件名解析通过后才由读取线程准备实际内容。
fn collect_runtime_log_files(
    source_id: SourceId,
    root: &SourceLocation,
    loader_config: &LoaderConfig,
    cancel_token: &AtomicBool,
) -> Result<Option<Vec<RuntimeAnalysisTarget>>> {
    let Some(files) = collect_analysis_files(
        root,
        loader_config.follow_symlinks,
        has_log_extension,
        cancel_token,
    )?
    else {
        return Ok(None);
    };
    let mut targets = Vec::with_capacity(files.len());
    for location in files {
        if cancel_token.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(label) = location.path().file_name() {
            targets.push(RuntimeAnalysisTarget {
                source_id,
                label: label.to_string_lossy().to_string(),
                path: location.display_path(),
                location,
                kind: RuntimeAnalysisTargetKind::File,
            });
        }
    }
    Ok(Some(targets))
}

/// 判断路径是否是 `.log` 文件，大小写不敏感。
fn has_log_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("log"))
        .unwrap_or(false)
}

/// Runtime 单文件解析结果；失败时直接转换为 UI 可展示的跳过记录。
type RuntimeParseOutcome = std::result::Result<RuntimeRequestRecord, RuntimeSkippedFile>;

/// 已完成文件名和真实读取位置解析的 Runtime 文件目标。
#[derive(Debug)]
struct PreparedRuntimeTarget {
    /// 目标在来源树展开结果中的原始顺序。
    order: usize,
    /// 来源树节点 ID。
    source_id: SourceId,
    /// 文件展示名称。
    label: String,
    /// 文件路径或虚拟路径。
    path: String,
    /// 已解析出的请求元信息。
    metadata: RuntimeFileMetadata,
    /// 实际读取位置；工作目录物化后统一为普通文件路径。
    location: SourceLocation,
}

/// 并行读取并解析 Runtime 文件，返回顺序仍保持来源树展开后的文件顺序。
fn read_runtime_requests_parallel(
    file_targets: Vec<RuntimeAnalysisTarget>,
    default_encoding: &str,
    cancel_token: &Arc<AtomicBool>,
) -> Vec<RuntimeParseOutcome> {
    let total_targets = file_targets.len();
    if total_targets == 0 {
        return Vec::new();
    }

    let mut outcomes = std::iter::repeat_with(|| None)
        .take(total_targets)
        .collect::<Vec<Option<RuntimeParseOutcome>>>();
    let mut prepared_targets = Vec::new();
    for (order, target) in file_targets.into_iter().enumerate() {
        if cancel_token.load(Ordering::Relaxed) {
            break;
        }
        match prepare_runtime_target(order, target) {
            Ok(prepared) => prepared_targets.push(prepared),
            Err(skipped_file) => outcomes[order] = Some(Err(skipped_file)),
        }
    }

    for (order, outcome) in
        read_prepared_runtime_requests_parallel(prepared_targets, default_encoding, cancel_token)
    {
        outcomes[order] = Some(outcome);
    }

    outcomes.into_iter().flatten().collect()
}

/// 解析 Runtime 目标的文件名和真实读取位置；失败时生成可展示跳过记录。
fn prepare_runtime_target(
    order: usize,
    target: RuntimeAnalysisTarget,
) -> std::result::Result<PreparedRuntimeTarget, RuntimeSkippedFile> {
    let source_id = target.source_id;
    let metadata = parse_runtime_file_name(&target.label).map_err(|error| RuntimeSkippedFile {
        source_id,
        label: target.label.clone(),
        reason: error.to_string(),
    })?;

    Ok(PreparedRuntimeTarget {
        order,
        source_id,
        label: target.label,
        path: target.path,
        metadata,
        location: target.location,
    })
}

/// 动态领取文件，避免大文件集中于一个静态分片；调用方按原始序号归位结果。
fn read_prepared_runtime_requests_parallel(
    prepared_targets: Vec<PreparedRuntimeTarget>,
    default_encoding: &str,
    cancel_token: &Arc<AtomicBool>,
) -> Vec<(usize, RuntimeParseOutcome)> {
    if prepared_targets.is_empty() {
        return Vec::new();
    }
    let worker_count = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(MAX_RUNTIME_PARSE_WORKERS)
        .min(prepared_targets.len())
        .max(1);
    let pending_targets = Mutex::new(VecDeque::from(prepared_targets));
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let pending_targets = &pending_targets;
            handles.push(scope.spawn(move || {
                let mut cache = RuntimeSqlCache::default();
                let mut outcomes = Vec::new();
                while !cancel_token.load(Ordering::Relaxed) {
                    let target = pending_targets
                        .lock()
                        .expect("Runtime 文件任务队列锁不应中毒")
                        .pop_front();
                    let Some(target) = target else { break };
                    let order = target.order;
                    if let Some(outcome) = read_prepared_runtime_request_outcome(
                        target,
                        default_encoding,
                        &mut cache,
                        cancel_token,
                    ) {
                        outcomes.push((order, outcome));
                    }
                }
                outcomes
            }));
        }
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("Runtime 解析工作线程不应 panic"))
            .collect()
    })
}

/// 读取失败转为跳过记录；取消中的文件不发布不完整结果，也不伪装成读取失败。
fn read_prepared_runtime_request_outcome(
    target: PreparedRuntimeTarget,
    default_encoding: &str,
    cache: &mut RuntimeSqlCache,
    cancel_token: &AtomicBool,
) -> Option<RuntimeParseOutcome> {
    let source_id = target.source_id;
    let label = target.label.clone();
    let outcome = read_prepared_runtime_request(target, default_encoding, cache, cancel_token)
        .map_err(|error| RuntimeSkippedFile {
            source_id,
            label,
            reason: format!("{error:#}"),
        });
    (!cancel_token.load(Ordering::Relaxed)).then_some(outcome)
}

/// 读取一个已准备好的 Runtime 文件并解析为请求记录。
fn read_prepared_runtime_request(
    target: PreparedRuntimeTarget,
    default_encoding: &str,
    cache: &mut RuntimeSqlCache,
    cancel_token: &AtomicBool,
) -> Result<RuntimeRequestRecord> {
    let sql_records = read_runtime_sql_records_from_location(
        &target.location,
        default_encoding,
        cache,
        cancel_token,
    )
    .with_context(|| format!("读取 Runtime 日志失败：{}", target.location.display_path()))?;
    Ok(build_request_record(
        0,
        target.source_id,
        target.label,
        target.path,
        target.metadata,
        sql_records,
    ))
}

/// 直接读取 Runtime 字节；UTF-8 流式失败时独立检测本文件编码，并复用已归一化的前缀 SQL。
fn read_runtime_sql_records_from_location(
    location: &SourceLocation,
    default_encoding: &str,
    cache: &mut RuntimeSqlCache,
    cancel_token: &AtomicBool,
) -> Result<Vec<RuntimeSqlRecord>> {
    ensure_runtime_not_cancelled(cancel_token)?;
    let path = location.prepare(&|| cancel_token.load(Ordering::Relaxed))?;
    match read_runtime_sql_records_from_utf8_file(path, cache, cancel_token) {
        Ok(records) => return Ok(records),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::InvalidData) => {}
        Err(error) => return Err(error),
    }
    ensure_runtime_not_cancelled(cancel_token)?;
    // 每个文件独立识别编码；其他文件的 GBK/Big5 提示不能证明本文件采用相同编码。
    let bytes =
        fs::read(path).with_context(|| format!("无法读取 Runtime 日志文件：{}", path.display()))?;
    ensure_runtime_not_cancelled(cancel_token)?;
    let decoded = decode_log_bytes(&bytes, default_encoding);
    parse_runtime_sql_records_with_cache(&decoded.text, cache, cancel_token)
}

/// 使用 UTF-8 流式读取本地 Runtime 日志，避免为大量小文件构造完整正文字符串。
fn read_runtime_sql_records_from_utf8_file(
    path: &Path,
    cache: &mut RuntimeSqlCache,
    cancel_token: &AtomicBool,
) -> Result<Vec<RuntimeSqlRecord>> {
    let file = fs::File::open(path)
        .with_context(|| format!("无法打开 Runtime 日志文件：{}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut parser = RuntimeSqlParser::new(cache, cancel_token);
    let mut line = String::new();
    let mut is_first_line = true;
    loop {
        ensure_runtime_not_cancelled(cancel_token)?;
        line.clear();
        let bytes_read = reader
            .read_line(&mut line)
            .with_context(|| format!("无法按 UTF-8 读取 Runtime 日志：{}", path.display()))?;
        if bytes_read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\n', '\r']);
        let content = if is_first_line {
            is_first_line = false;
            trimmed.strip_prefix('\u{FEFF}').unwrap_or(trimmed)
        } else {
            trimmed
        };
        parser.push_line(content)?;
    }
    parser.finish()
}

/// 解析阶段统一检查取消；调用方将取消与真实读取、词法错误分别处理。
fn ensure_runtime_not_cancelled(cancel_token: &AtomicBool) -> Result<()> {
    if cancel_token.load(Ordering::Relaxed) {
        bail!("已取消 Runtime 分析");
    }
    Ok(())
}

/// 从文件名中解析请求元信息。
fn parse_runtime_file_name(label: &str) -> Result<RuntimeFileMetadata> {
    let stem = Path::new(label)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| anyhow!("文件名缺少有效 Runtime 元信息"))?;
    let parts = stem.split('&').collect::<Vec<_>>();
    if parts.len() != 6 {
        bail!("文件名不符合 Runtime 格式");
    }

    let request_duration_ms = parse_unsigned_field(parts[0], "请求耗时")?;
    let username = parts[1].to_string();
    let request_path = runtime_request_path_from_api(parts[2]);
    if request_path.is_empty() {
        bail!("文件名缺少请求 API");
    }
    let request_timestamp_ms = parts[3]
        .parse::<i64>()
        .with_context(|| format!("请求时间戳不是有效毫秒值：{}", parts[3]))?;
    let socket_duration_ms = parse_unsigned_field(parts[4], "socket 耗时")?;
    let security_check_ms = parse_unsigned_field(parts[5], "安全校验耗时")?;

    Ok(RuntimeFileMetadata {
        username,
        request_path,
        request_duration_ms,
        request_timestamp_ms,
        socket_duration_ms,
        security_check_ms,
    })
}

/// 将文件名中的接口字段转换为展示请求地址。
fn runtime_request_path_from_api(raw_api: &str) -> String {
    raw_api.replace('_', "/")
}

/// 解析文件名中的无符号毫秒字段。
fn parse_unsigned_field(raw: &str, field_label: &str) -> Result<u64> {
    raw.parse::<u64>()
        .with_context(|| format!("{field_label}不是有效毫秒值：{raw}"))
}

/// Runtime 文件名中的请求元信息。
#[derive(Clone, Debug, Eq, PartialEq)]
struct RuntimeFileMetadata {
    /// 用户名。
    username: String,
    /// 请求地址。
    request_path: String,
    /// 请求总耗时。
    request_duration_ms: u64,
    /// 请求时间戳。
    request_timestamp_ms: i64,
    /// socket 耗时。
    socket_duration_ms: u64,
    /// 安全校验耗时。
    security_check_ms: u64,
}

/// 根据元信息和 SQL 明细构造请求记录。
fn build_request_record(
    index: usize,
    source_id: SourceId,
    label: String,
    path: String,
    metadata: RuntimeFileMetadata,
    sql_records: Vec<RuntimeSqlRecord>,
) -> RuntimeRequestRecord {
    let sql_total_execute_ms = sql_records
        .iter()
        .map(|record| record.execute_ms)
        .sum::<u64>();
    let is_slow_sql_request = metadata.request_duration_ms > 0
        && sql_total_execute_ms.saturating_mul(100)
            > metadata
                .request_duration_ms
                .saturating_mul(SLOW_SQL_REQUEST_PERCENT);
    let username = metadata.username;
    let username_lowercase = username.to_lowercase();
    let request_path = metadata.request_path;
    let request_time_label = format_request_time_millis(metadata.request_timestamp_ms);

    RuntimeRequestRecord {
        index,
        source_id,
        label,
        path,
        username,
        username_lowercase,
        request_path,
        request_duration_ms: metadata.request_duration_ms,
        request_timestamp_ms: metadata.request_timestamp_ms,
        request_time_label,
        socket_duration_ms: metadata.socket_duration_ms,
        security_check_ms: metadata.security_check_ms,
        sql_records,
        sql_total_execute_ms,
        is_slow_sql_request,
    }
}

/// 将毫秒时间戳格式化为本地时间。
fn format_request_time_millis(timestamp_ms: i64) -> String {
    Local
        .timestamp_millis_opt(timestamp_ms)
        .single()
        .map(|datetime| datetime.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
        .unwrap_or_else(|| timestamp_ms.to_string())
}

/// Runtime SQL 文本增量解析器。
#[derive(Debug)]
struct RuntimeSqlParser<'a> {
    /// 已完成解析的 SQL 明细。
    records: Vec<RuntimeSqlRecord>,
    /// 当前正在收集的 SQL 明细。
    current: Option<RuntimeSqlRecord>,
    /// 同一个工作线程内跨文件复用的有界缓存。
    cache: &'a mut RuntimeSqlCache,
    /// 每行与每条 SQL 检查取消，避免大文件必须完整解析后才能退出。
    cancel_token: &'a AtomicBool,
}

impl<'a> RuntimeSqlParser<'a> {
    fn new(cache: &'a mut RuntimeSqlCache, cancel_token: &'a AtomicBool) -> Self {
        Self {
            records: Vec::new(),
            current: None,
            cache,
            cancel_token,
        }
    }
    /// 追加一行 Runtime 日志内容。
    fn push_line(&mut self, line: &str) -> Result<()> {
        ensure_runtime_not_cancelled(self.cancel_token)?;
        if let Some(record) = parse_runtime_sql_start_line(line) {
            self.flush_current()?;
            self.current = Some(record);
            return Ok(());
        }

        // 不符合 5 个耗时前缀的行视为上一条 SQL 的换行续写；文件开头的杂散行直接忽略。
        if let Some(current) = self.current.as_mut() {
            if !current.sql_text.is_empty() {
                current.sql_text.push('\n');
            }
            current.sql_text.push_str(line);
        }
        Ok(())
    }

    /// 完成解析并返回 SQL 明细。
    fn finish(mut self) -> Result<Vec<RuntimeSqlRecord>> {
        self.flush_current()?;
        Ok(self.records)
    }

    /// 把当前 SQL 明细写入结果。
    fn flush_current(&mut self) -> Result<()> {
        ensure_runtime_not_cancelled(self.cancel_token)?;
        if let Some(mut record) = self.current.take() {
            record.normalized_sql = self.cache.normalize(&record.sql_text)?;
            ensure_runtime_not_cancelled(self.cancel_token)?;
            self.records.push(record);
        }
        Ok(())
    }
}

/// 尝试把一行解析为新的 SQL 明细起始行。
fn parse_runtime_sql_start_line(line: &str) -> Option<RuntimeSqlRecord> {
    let (execute_ms, rest) = parse_duration_token(line.trim_start())?;
    let (acquire_connection_ms, rest) = parse_duration_token(rest.trim_start())?;
    let (commit_ms, rest) = parse_duration_token(rest.trim_start())?;
    let (release_connection_ms, rest) = parse_duration_token(rest.trim_start())?;
    let (parse_result_ms, rest) = parse_duration_token(rest.trim_start())?;

    Some(RuntimeSqlRecord {
        execute_ms,
        acquire_connection_ms,
        commit_ms,
        release_connection_ms,
        parse_result_ms,
        sql_text: rest.trim_start().to_string(),
        normalized_sql: String::new(),
    })
}

/// 解析形如 `12ms` 或裸数字 `12` 的毫秒耗时 token，并返回剩余字符串。
fn parse_duration_token(text: &str) -> Option<(u64, &str)> {
    let token_end = text
        .find(|character: char| character.is_ascii_whitespace())
        .unwrap_or(text.len());
    let token = &text[..token_end];
    let millis_text = token.strip_suffix("ms").unwrap_or(token);
    let millis = millis_text.parse::<u64>().ok()?;
    Some((millis, &text[token_end..]))
}

/// 解析完整文本中的 SQL 明细。
#[cfg(test)]
fn parse_runtime_sql_records(text: &str) -> Result<Vec<RuntimeSqlRecord>> {
    parse_runtime_sql_records_with_cache(
        text,
        &mut RuntimeSqlCache::default(),
        &AtomicBool::new(false),
    )
}

/// 复用线程缓存解析解码后的文本；取消不能返回部分 SQL 列表。
fn parse_runtime_sql_records_with_cache(
    text: &str,
    cache: &mut RuntimeSqlCache,
    cancel_token: &AtomicBool,
) -> Result<Vec<RuntimeSqlRecord>> {
    let mut parser = RuntimeSqlParser::new(cache, cancel_token);
    for line in text.lines() {
        parser.push_line(line)?;
    }
    parser.finish()
}

#[cfg(test)]
mod tests {

    /// 构造一个永不取消的取消标记，供不关注取消路径的用例复用。
    fn test_cancel_token() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    use crate::config::paths::isolated_test_dir;
    use crate::loader::SourceLocation;

    use super::*;

    /// 创建 Runtime 分析测试使用的隔离临时目录。
    fn runtime_test_dir(label: &str) -> PathBuf {
        let dir = isolated_test_dir(&format!("runtime-analysis-{label}"));
        fs::create_dir_all(&dir).expect("应能创建 Runtime 测试目录");
        dir
    }

    /// 验证标准文件名会被解析为请求元信息，且 API 下划线会转为斜杠。
    #[test]
    fn parses_runtime_file_name() {
        let request = parse_runtime_request_text(
            SourceId(1),
            "6007&wangyx&_api_workflow_reqform_requestOperation&1782368843095&0&153.log",
            "/tmp/runtime.log",
            "1ms 0ms 0ms 0ms 0ms select 1",
        )
        .expect("应能解析 Runtime 文件");

        assert_eq!(request.username, "wangyx");
        assert_eq!(
            request.request_path,
            "/api/workflow/reqform/requestOperation"
        );
        assert_eq!(request.request_duration_ms, 6007);
        assert_eq!(request.socket_duration_ms, 0);
        assert_eq!(request.security_check_ms, 153);
        assert_eq!(request.sql_records.len(), 1);
    }

    /// 验证文件名允许空用户名，但必须保留 6 个字段。
    #[test]
    fn parses_empty_username() {
        let request = parse_runtime_request_text(
            SourceId(1),
            "12274&&_join_apmagent.jsp&1782368723387&1&2.log",
            "/tmp/runtime.log",
            "",
        )
        .expect("空用户名是合法 Runtime 文件名");

        assert_eq!(request.username, "");
        assert_eq!(request.request_path, "/join/apmagent.jsp");
        assert!(request.sql_records.is_empty());
    }

    /// 验证坏文件名会被跳过而不是产生错误数据。
    #[test]
    fn rejects_bad_file_name() {
        let error =
            parse_runtime_request_text(SourceId(1), "plain.log", "/tmp/plain.log", "").unwrap_err();

        assert!(error.to_string().contains("Runtime 格式"));
    }

    /// 验证 SQL 起始行和换行 SQL 文本会合并为同一条记录。
    #[test]
    fn parses_multiline_sql_records() {
        let request = parse_runtime_request_text(
            SourceId(1),
            "100&user&_api_demo&1782368843095&0&0.log",
            "/tmp/runtime.log",
            "1ms 2ms 3ms 4ms 5ms select *\nfrom table_a\n6ms 0ms 0ms 0ms 0ms update table_b",
        )
        .expect("应能解析多行 SQL");

        assert_eq!(request.sql_records.len(), 2);
        assert_eq!(request.sql_records[0].execute_ms, 1);
        assert_eq!(request.sql_records[0].sql_text, "select *\nfrom table_a");
        assert_eq!(
            request.sql_records[0].normalized_sql,
            "select * from table_a"
        );
        assert_eq!(request.sql_records[1].sql_text, "update table_b");
    }

    /// 验证文件开头的非 SQL 行会被忽略，缺失字段的行不会误判为 SQL。
    #[test]
    fn ignores_orphan_and_incomplete_lines() {
        let request = parse_runtime_request_text(
            SourceId(1),
            "100&user&_api_demo&1782368843095&0&0.log",
            "/tmp/runtime.log",
            "header\n1ms 2ms 3ms 4ms select missing\n7ms 0ms 0ms 0ms 0ms select ok",
        )
        .expect("应能忽略异常行");

        assert_eq!(request.sql_records.len(), 1);
        assert_eq!(request.sql_records[0].sql_text, "select ok");
    }

    /// 验证慢 SQL 请求按 SQL 累积耗时是否超过请求总耗时 90% 计算。
    #[test]
    fn marks_slow_sql_request_by_cumulative_sql_ratio() {
        let slow = parse_runtime_request_text(
            SourceId(1),
            "100&user&_api_demo&1782368843095&0&0.log",
            "/tmp/slow.log",
            "91ms 0ms 0ms 0ms 0ms select slow",
        )
        .expect("应能解析慢请求");
        let fast = parse_runtime_request_text(
            SourceId(2),
            "100&user&_api_demo&1782368843096&0&0.log",
            "/tmp/fast.log",
            "90ms 0ms 0ms 0ms 0ms select not slow",
        )
        .expect("应能解析普通请求");

        assert!(slow.is_slow_sql_request);
        assert!(!fast.is_slow_sql_request);
    }

    /// 验证相同请求地址会合并，并计算平均耗时和慢 SQL 比例。
    #[test]
    fn aggregates_requests_by_request_path() {
        let mut first = parse_runtime_request_text(
            SourceId(1),
            "100&alice&_api_demo&1782368843095&0&0.log",
            "/tmp/one.log",
            "91ms 0ms 0ms 0ms 0ms select slow",
        )
        .expect("应能解析第一条请求");
        let mut second = parse_runtime_request_text(
            SourceId(2),
            "300&bob&_api_demo&1782368843096&0&0.log",
            "/tmp/two.log",
            "1ms 0ms 0ms 0ms 0ms select fast",
        )
        .expect("应能解析第二条请求");
        first.index = 0;
        second.index = 1;

        let result = build_runtime_analysis_result(vec![first, second], Vec::new(), 2, false);

        assert_eq!(result.summaries.len(), 1);
        assert_eq!(result.summaries[0].request_count, 2);
        assert_eq!(result.summaries[0].average_duration_ms, 200.0);
        assert_eq!(result.summaries[0].slow_request_count, 1);
        assert_eq!(result.summaries[0].slow_sql_ratio, 0.5);
        assert_eq!(result.total_sql_records, 2);
        assert_eq!(
            build_runtime_slow_sql_rows_for_filter(
                &result,
                &RuntimeAnalysisFilterSnapshot::default()
            )[0]
            .average_execute_ms(),
            91.0
        );
    }

    /// 验证 SQL 归一化会消除常见参数差异，并保留可读的结构文本。
    #[test]
    fn normalizes_runtime_sql_literals_to_structure() {
        let first =
            normalize_runtime_sql_structure("SELECT * FROM user WHERE id = 1 AND name = 'Alice'")
                .expect("应归一化 SQL");
        let second =
            normalize_runtime_sql_structure("select  *  from user where id = 2 and name = 'Bob'")
                .expect("应归一化 SQL");

        assert_eq!(first, "select * from user where id = ? and name = ?");
        assert_eq!(first, second);
    }

    /// 验证布尔、空值、科学计数法和 IN 参数列表不会干扰 SQL 频率聚合。
    #[test]
    fn normalizes_runtime_sql_common_parameter_shapes() {
        let normalized = normalize_runtime_sql_structure(
            "select * from orders where enabled = true and deleted_at is null and price > -1.5e3 and id in (1, 2, 3)",
        ).expect("应归一化 SQL");

        assert_eq!(
            normalized,
            "select * from orders where enabled = ? and deleted_at is ? and price > ? and id in (?)"
        );
    }

    /// 验证 Runtime 关键字匹配按需构造搜索文本，不依赖解析阶段预计算字段。
    #[test]
    fn runtime_filter_keyword_matches_without_parse_time_search_text() {
        let request = parse_runtime_request_text(
            SourceId(1),
            "120&ALICE&_api_demo&1782368843095&3&4.log",
            "/tmp/runtime.log",
            "15ms 1ms 2ms 3ms 4ms SELECT * FROM users WHERE id = 42",
        )
        .expect("应能解析 Runtime 日志");

        assert!(request.username_lowercase.contains("alice"));
        let result = build_runtime_analysis_result(vec![request], Vec::new(), 1, false);
        let rows = build_runtime_analysis_filter_rows(
            &result,
            RuntimeAnalysisFilterSnapshot {
                keyword: "id = ?".to_string(),
                ..Default::default()
            },
            &AtomicBool::new(false),
        )
        .expect("未取消的过滤应完成");
        assert_eq!(rows.sql_indices_by_request.get(&0), Some(&vec![0]));
        assert_eq!(rows.summaries[0].request_count, 1);
    }

    /// 验证统一过滤缓存只产出统计和可见 SQL 索引，SQL 分析结果改为按需构建。
    #[test]
    fn builds_shared_runtime_filter_rows_without_sql_analysis_rows() {
        let mut first = parse_runtime_request_text(
            SourceId(1),
            "100&alice&_api_sql&1000&0&0.log",
            "/tmp/sql-a.log",
            "10 0 0 0 0 select * from users where id = 1",
        )
        .expect("应能解析第一条 SQL 测试日志");
        let mut second = parse_runtime_request_text(
            SourceId(2),
            "100&alice&_api_sql&2000&0&0.log",
            "/tmp/sql-b.log",
            "30 0 0 0 0 select * from users where id = 2",
        )
        .expect("应能解析第二条 SQL 测试日志");
        let mut third = parse_runtime_request_text(
            SourceId(3),
            "100&bob&_api_sql&3000&0&0.log",
            "/tmp/sql-c.log",
            "50 0 0 0 0 select * from orders where status = 'PAID'",
        )
        .expect("应能解析第三条 SQL 测试日志");
        first.index = 0;
        second.index = 1;
        third.index = 2;
        let result =
            build_runtime_analysis_result(vec![first, second, third], Vec::new(), 3, false);

        let rows = build_runtime_analysis_filter_rows(
            &result,
            RuntimeAnalysisFilterSnapshot {
                keyword: "id = 2".to_string(),
                username: "alice".to_string(),
                start_time: String::new(),
                end_time: String::new(),
            },
            &AtomicBool::new(false),
        )
        .expect("未取消的过滤应完成");

        assert_eq!(rows.summaries.len(), 1);
        assert_eq!(rows.summaries[0].request_count, 1);
        assert_eq!(
            rows.sql_indices_by_request
                .get(&1)
                .cloned()
                .unwrap_or_default(),
            vec![0]
        );
        let filter = RuntimeAnalysisFilterSnapshot {
            keyword: "id = 2".to_string(),
            username: "alice".to_string(),
            start_time: String::new(),
            end_time: String::new(),
        };
        assert_eq!(
            build_runtime_sql_frequency_rows_for_filter(&result, &filter)[0].execute_count,
            1
        );
        assert_eq!(
            build_runtime_slow_sql_rows_for_filter(&result, &filter)[0].average_execute_ms(),
            30.0
        );
    }

    /// 验证本地 UTF-8 Runtime 文件可以走流式逐行解析快路径。
    #[test]
    fn streams_utf8_runtime_file_lines() {
        let dir = runtime_test_dir("stream_utf8");
        let path = dir.join("100&u&_api_stream&1782368843095&0&0.log");
        fs::write(
            &path,
            "\u{FEFF}1ms 0ms 0ms 0ms 0ms select *\nfrom table_a\n2ms 0ms 0ms 0ms 0ms select 2",
        )
        .expect("应能写入 UTF-8 Runtime 日志");

        let records = read_runtime_sql_records_from_location(
            &SourceLocation::LocalPath(path),
            "UTF-8",
            &mut RuntimeSqlCache::default(),
            &AtomicBool::new(false),
        )
        .expect("应能流式读取 Runtime 日志");

        assert_eq!(records.len(), 2);
        assert_eq!(records[0].sql_text, "select *\nfrom table_a");
        assert_eq!(records[1].sql_text, "select 2");
    }

    /// 验证本地目录递归会收集子目录中的 `.log` 文件，并跳过其他扩展名。
    #[test]
    fn expands_local_directory_recursively() {
        let dir = runtime_test_dir("recursive");
        let child_dir = dir.join("child");
        fs::create_dir(&child_dir).expect("应能创建子目录");
        fs::write(
            dir.join("100&u&_api_one&1782368843095&0&0.log"),
            "1ms 0ms 0ms 0ms 0ms select 1",
        )
        .expect("应能写入根日志");
        fs::write(
            child_dir.join("200&u&_api_two&1782368843096&0&0.log"),
            "1ms 0ms 0ms 0ms 0ms select 2",
        )
        .expect("应能写入子日志");
        fs::write(child_dir.join("ignore.txt"), "ignore").expect("应能写入非日志");

        let targets = collect_runtime_log_files(
            SourceId(7),
            &SourceLocation::LocalPath(dir.clone()),
            &LoaderConfig::default(),
            &AtomicBool::new(false),
        )
        .expect("应能递归收集日志")
        .expect("收集未被取消");

        assert_eq!(targets.len(), 2);
        assert!(
            targets
                .iter()
                .all(|target| target.kind == RuntimeAnalysisTargetKind::File)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 验证开启跟随符号链接时，目录回环不会导致 Runtime 递归扫描卡死。
    #[cfg(unix)]
    #[test]
    fn runtime_directory_recursion_skips_symlink_cycles() {
        let dir = runtime_test_dir("symlink-cycle");
        fs::write(
            dir.join("100&u&_api_one&1782368843095&0&0.log"),
            "1ms 0ms 0ms 0ms 0ms select 1",
        )
        .expect("应能写入 Runtime 日志");
        std::os::unix::fs::symlink(&dir, dir.join("loop")).expect("应能创建目录符号链接回环");
        let config = LoaderConfig {
            follow_symlinks: true,
            ..LoaderConfig::default()
        };

        let targets = collect_runtime_log_files(
            SourceId(8),
            &SourceLocation::LocalPath(dir.clone()),
            &config,
            &AtomicBool::new(false),
        )
        .expect("应能在符号链接回环中完成收集")
        .expect("收集未被取消");

        assert_eq!(targets.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 验证 GBK 编码文件可以通过统一读取器自动识别并解析中文 SQL。
    #[test]
    fn analyzes_gbk_encoded_runtime_file() {
        let dir = runtime_test_dir("gbk");
        let path = dir.join("100&u&_api_demo&1782368843095&0&0.log");
        let (bytes, _, _) = encoding_rs::GBK.encode("1ms 0ms 0ms 0ms 0ms select '中文'");
        let mut file = fs::File::create(&path).expect("应能创建 GBK 日志");
        file.write_all(&bytes).expect("应能写入 GBK 日志");

        let result = analyze_runtime_targets(
            vec![RuntimeAnalysisTarget {
                source_id: SourceId(1),
                location: SourceLocation::LocalPath(path.clone()),
                label: path.file_name().unwrap().to_string_lossy().to_string(),
                path: path.display().to_string(),
                kind: RuntimeAnalysisTargetKind::File,
            }],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );

        assert_eq!(result.requests.len(), 1);
        assert!(result.requests[0].sql_records[0].sql_text.contains("中文"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// 验证已置位的取消标记会让 Runtime 分析立即收敛为取消结果，而不是产出完整统计。
    #[test]
    fn runtime_analysis_reports_cancellation() {
        let dir = runtime_test_dir("cancel");
        let target = dir.join("100&u&_api_cancel&1782368843095&0&0.log");
        fs::write(&target, "1ms 0ms 0ms 0ms 0ms select 1").expect("应能写入 Runtime 测试日志");

        let cancel_token = Arc::new(AtomicBool::new(true));
        let result = analyze_runtime_targets(
            vec![RuntimeAnalysisTarget {
                source_id: SourceId(1),
                location: SourceLocation::LocalPath(target.clone()),
                label: target.file_name().unwrap().to_string_lossy().to_string(),
                path: target.display().to_string(),
                kind: RuntimeAnalysisTargetKind::File,
            }],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            cancel_token,
        );

        assert!(result.was_cancelled, "取消标记置位后结果必须标记为已取消");
        assert_eq!(result.requests.len(), 0, "取消后不应产出请求记录");
        assert_eq!(result.total_files, 0, "取消发生在展开阶段，不应进入解析");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 验证并行解析不会改变来源树展开后的请求顺序。
    #[test]
    fn parallel_runtime_analysis_keeps_source_order() {
        let dir = runtime_test_dir("parallel-order");
        let first = dir.join("100&u&_api_first&1782368843095&0&0.log");
        let second = dir.join("200&u&_api_second&1782368843096&0&0.log");
        fs::write(&first, "1ms 0ms 0ms 0ms 0ms select first").expect("应能写入第一条日志");
        fs::write(&second, "1ms 0ms 0ms 0ms 0ms select second").expect("应能写入第二条日志");

        let result = analyze_runtime_targets(
            vec![
                RuntimeAnalysisTarget {
                    source_id: SourceId(1),
                    location: SourceLocation::LocalPath(second.clone()),
                    label: second.file_name().unwrap().to_string_lossy().to_string(),
                    path: second.display().to_string(),
                    kind: RuntimeAnalysisTargetKind::File,
                },
                RuntimeAnalysisTarget {
                    source_id: SourceId(2),
                    location: SourceLocation::LocalPath(first.clone()),
                    label: first.file_name().unwrap().to_string_lossy().to_string(),
                    path: first.display().to_string(),
                    kind: RuntimeAnalysisTargetKind::File,
                },
            ],
            "UTF-8".to_string(),
            LoaderConfig::default(),
            test_cancel_token(),
        );

        assert_eq!(result.requests.len(), 2);
        assert_eq!(result.requests[0].request_path, "/api/second");
        assert_eq!(result.requests[0].index, 0);
        assert_eq!(result.requests[1].request_path, "/api/first");
        assert_eq!(result.requests[1].index, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 验证双引号、反引号标识符保留名称与大小写，防止跨表错误合并。
    #[test]
    fn sql_normalization_preserves_quoted_identifiers() {
        let normalize = |sql| normalize_runtime_sql_structure(sql).expect("应归一化合法 SQL");
        assert_ne!(
            normalize(r#"select "a" from "orders""#),
            normalize(r#"select "b" from "users""#)
        );
        assert_ne!(
            normalize(r#"select "Name" from t"#),
            normalize(r#"select "name" from t"#)
        );
        assert_eq!(
            normalize(r#"select "a""b" from `orders` where id=1"#),
            r#"select "a""b" from `orders` where id = ?"#
        );
    }

    /// 验证二元加减不会作为数值符号吞掉，空白变化也不会拆成不同结构。
    #[test]
    fn sql_normalization_distinguishes_operators_and_unary_signs() {
        let normalize = |sql| normalize_runtime_sql_structure(sql).expect("应归一化合法 SQL");
        assert_ne!(
            normalize("select amount+1 from orders"),
            normalize("select amount-1 from orders")
        );
        assert_eq!(
            normalize("select amount+1 from orders"),
            normalize("SELECT amount + 2 FROM orders")
        );
        assert_eq!(
            normalize("select -1, +2, 1e-3, .5 from t where n > -3"),
            "select ?, ?, ?, ? from t where n > ?"
        );
        assert_eq!(normalize("select n - -1 from t"), "select n - ? from t");
        assert_ne!(
            normalize("select n >= 1 from t"),
            normalize("select n > 1 from t")
        );
    }

    /// 验证字符串中的引号、注释符号和美元引号不会被当作 SQL 结构。
    #[test]
    fn sql_normalization_handles_escaped_and_dollar_literals() {
        let normalized = normalize_runtime_sql_structure(
            "select 'it''s -- text', $$value+1$$, $tag$other$tag$ from t /* ordinary comment */ where id in (1,2)",
        ).expect("应正确处理引号与注释");
        assert_eq!(normalized, "select ?, ?, ? from t where id in (?)");
    }

    /// 验证词法不完整不会静默产出错误聚合键，而是通过文件跳过信息报告失败。
    #[test]
    fn malformed_sql_is_reported_instead_of_grouped() {
        assert!(normalize_runtime_sql_structure("select 'unfinished").is_err());
        assert!(normalize_runtime_sql_structure("select /* unfinished").is_err());
        let error = parse_runtime_request_text(
            SourceId(1),
            "100&u&_api_bad&1000&0&0.log",
            "bad.log",
            "1 0 0 0 0 select 'unfinished",
        )
        .expect_err("应报告不完整 SQL");
        assert!(error.to_string().contains("SQL 结构归一化失败"));
    }

    /// 验证同批多个工作线程各自读取混合编码文件，前一个文件不污染后续 UTF-8。
    #[test]
    fn mixed_runtime_file_encodings_are_detected_independently() {
        let dir = runtime_test_dir("mixed-encoding");
        let mut targets = Vec::new();
        for index in 0..(MAX_RUNTIME_PARSE_WORKERS * 2) {
            let path = dir.join(format!("100&u&_api_mixed&{}&0&0.log", 1000 + index));
            let text = "1 0 0 0 0 select '用户'";
            let bytes = if index % 2 == 0 {
                encoding_rs::GBK.encode(text).0.into_owned()
            } else {
                text.as_bytes().to_vec()
            };
            fs::write(&path, bytes).expect("应写入混合编码日志");
            targets.push(RuntimeAnalysisTarget {
                source_id: SourceId(index + 1),
                label: path.file_name().unwrap().to_string_lossy().into_owned(),
                path: path.display().to_string(),
                location: SourceLocation::LocalPath(path),
                kind: RuntimeAnalysisTargetKind::File,
            });
        }
        let result = analyze_runtime_targets(
            targets,
            "UTF-8".into(),
            LoaderConfig::default(),
            test_cancel_token(),
        );
        assert!(
            result.skipped_files.is_empty(),
            "{:?}",
            result.skipped_files
        );
        assert_eq!(result.requests.len(), MAX_RUNTIME_PARSE_WORKERS * 2);
        assert!(
            result
                .requests
                .iter()
                .all(|request| request.sql_records[0].sql_text == "select '用户'")
        );
        fs::remove_dir_all(dir).expect("应清理混合编码测试目录");
    }

    /// 验证 UTF-8 快路径读失败会如实上报，不通过重复解码掩盖文件不存在。
    #[test]
    fn runtime_file_read_errors_are_reported() {
        let dir = runtime_test_dir("missing-runtime");
        let missing = SourceLocation::LocalPath(dir.join("missing.log"));
        let error = read_runtime_sql_records_from_location(
            &missing,
            "UTF-8",
            &mut RuntimeSqlCache::default(),
            &AtomicBool::new(false),
        )
        .expect_err("缺失文件必须失败");
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
        fs::remove_dir_all(dir).expect("应清理缺失文件测试目录");
    }
}

#[cfg(test)]
mod performance_tests;
