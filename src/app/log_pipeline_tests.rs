//! 验证同批普通文件和 ZIP 成员从来源加载到各业务入口的内容与路径一致。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rig_core::tool::Tool;
use tokio_util::sync::CancellationToken;
use zip::write::SimpleFileOptions;

use super::{
    ArgusApp, ConfigManager, LogFileReader, OpenLogRequest, SourceId, SourceTreeNode,
    SourceTreeScanner,
};
use crate::agent::session::{AgentBudget, AgentOperationContext};
use crate::agent::tools::{ReadFileArgs, ReadFileTool};
use crate::agent::{SourceScopeSnapshot, prepare_agent_source_scope};
use crate::analysis::jstack::{JstackThreadState, analyze_jstack_targets};
use crate::analysis::runtime::analyze_runtime_targets;
use crate::config::paths::temporary_test_dir;
use crate::loader::workspace::materialize_sources;
use crate::loader::zip_workspace::try_load_zip;
use crate::search::search_engine::{SearchEngine, SearchQuery, SearchRequest, SearchTarget};

const RUNTIME_NAME: &str = "100&tester&_api_jobs&1782368843095&0&0.log";
const RUNTIME_TEXT: &str = "8ms 0ms 0ms 0ms 0ms select 'worker'\r\n";
const JSTACK_NAME: &str = "jstack.log";
const JSTACK_TEXT: &str = "\"worker\" #1 prio=5 runnable\n   java.lang.Thread.State: RUNNABLE\n";

/// 普通文件和 ZIP 使用同一份文本，附加成员用于验证各入口按需准备的范围。
fn create_inputs(dir: &Path, extra_members: &[(&str, &str)]) -> (Vec<PathBuf>, PathBuf) {
    let zip_path = dir.join("daily.zip");
    let mut archive = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
    let mut inputs = Vec::new();
    for (folder, name, text) in [
        ("runtime", RUNTIME_NAME, RUNTIME_TEXT),
        ("threads", JSTACK_NAME, JSTACK_TEXT),
    ] {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        inputs.push(path);
        archive
            .start_file(format!("{folder}/{name}"), SimpleFileOptions::default())
            .unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    for &(name, text) in extra_members {
        archive
            .start_file(name, SimpleFileOptions::default())
            .unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    archive.finish().unwrap();
    (inputs, zip_path)
}

/// 直接把节点位置交给搜索引擎，避免测试在搜索前提前准备 ZIP 成员。
fn search_target(node: &SourceTreeNode) -> SearchTarget {
    SearchTarget {
        source_id: node.id,
        location: node.location.clone(),
        label: node.label.clone(),
        path: node.location.display_path(),
    }
}

/// 文件和目录按真实应用入口收集，验证 Runtime 和 Jstack 对同一组输入的识别结果。
fn check_analysis(app: &ArgusApp, runtime_ids: &[SourceId], jstack_ids: &[SourceId], count: usize) {
    let cancel = Arc::new(AtomicBool::new(false));
    let runtime = analyze_runtime_targets(
        app.runtime_targets_from_source_ids(runtime_ids),
        "UTF-8".into(),
        app.config.loader.clone(),
        cancel.clone(),
    );
    assert!(runtime.skipped_files.is_empty());
    assert_eq!(runtime.request_count(), count);
    assert_eq!(runtime.total_sql_records, count);
    assert!(runtime.requests.iter().all(|request| {
        request.request_path == "/api/jobs" && request.sql_total_execute_ms == 8
    }));
    let jstack = analyze_jstack_targets(
        app.jstack_targets_from_source_ids(jstack_ids),
        "UTF-8".into(),
        app.config.loader.clone(),
        cancel,
    );
    assert!(jstack.skipped_snapshots.is_empty());
    assert_eq!(jstack.snapshot_count(), count);
    assert!(jstack.snapshots.iter().all(|snapshot| {
        snapshot.samples.len() == 1
            && snapshot.samples[0].thread_name == "worker"
            && snapshot.samples[0].state == JstackThreadState::Runnable
    }));
}

/// 仅执行本地读取工具，直接验证模型拿到的相对路径，无需配置或请求模型服务。
async fn check_agent_reads(scope: SourceScopeSnapshot) {
    scope.prepare_workspace(&CancellationToken::new()).unwrap();
    let scope = Arc::new(scope);
    let (event_sender, _events) = async_channel::bounded(1);
    let (_decisions, bash_decision_receiver) = async_channel::bounded(1);
    let reader = ReadFileTool(Arc::new(AgentOperationContext {
        scope: scope.clone(),
        budget: Arc::new(AgentBudget::balanced()),
        cancellation: CancellationToken::new(),
        event_sender,
        bash_decision_receiver,
        accepted_user_messages: Default::default(),
        pending_user_messages: Default::default(),
        bash_pending_approvals: Default::default(),
    }));
    assert_eq!(scope.sources.len(), 4);
    for source in scope.sources.iter() {
        assert_eq!(
            source.absolute_path,
            scope.workspace_root.join(&source.workspace_path)
        );
        let output = reader
            .call(ReadFileArgs {
                path: source.workspace_path.clone(),
                offset_line: None,
                max_lines: None,
            })
            .await
            .expect("来源清单的每个相对路径都应能直接读取");
        let result = serde_json::to_value(output).unwrap();
        assert_eq!(result["path"], source.workspace_path);
        assert_eq!(
            result["content"],
            fs::read_to_string(&source.absolute_path).unwrap()
        );
    }
}

/// 普通日志直接选文件，ZIP 日志按子目录分析，覆盖来源树及真实目录两种收集方式。
#[tokio::test]
async fn plain_files_and_zip_members_share_read_search_analysis_and_agent_paths() {
    let dir = temporary_test_dir("log-pipeline");
    let mut app =
        ArgusApp::new_with_config_manager(ConfigManager::new(dir.path().join("settings.toml")));
    let (mut inputs, zip_path) = create_inputs(dir.path(), &[]);
    inputs.push(zip_path);

    let cancellation = CancellationToken::new();
    let config = app.config.loader.clone();
    let workspace = materialize_sources(
        &inputs,
        &config,
        &app.archive_passwords,
        &cancellation,
        None,
    )
    .unwrap();
    assert!(workspace.warnings.is_empty());
    assert_eq!(workspace.materialized_files, 4);
    let roots = workspace
        .roots
        .iter()
        .map(|root| root.path.clone())
        .collect();
    let scan = SourceTreeScanner::scan_paths(roots, config, cancellation, None).unwrap();
    assert!(scan.warnings.is_empty());
    assert!(app.apply_load_report(scan));

    let mut targets = Vec::new();
    let mut runtime_ids = Vec::new();
    let mut jstack_ids = Vec::new();
    for &id in app.source_registry.tree_order_source_ids() {
        let node = app.source_registry.node(id).unwrap();
        match node.label.as_str() {
            "runtime" => runtime_ids.push(id),
            "threads" => jstack_ids.push(id),
            RUNTIME_NAME if node.parent_id.is_none() => runtime_ids.push(id),
            JSTACK_NAME if node.parent_id.is_none() => jstack_ids.push(id),
            _ => {}
        }
        if !node.kind.is_log_candidate() {
            continue;
        }
        let expected = match node.label.as_str() {
            RUNTIME_NAME => RUNTIME_TEXT,
            JSTACK_NAME => JSTACK_TEXT,
            name => panic!("出现意外日志来源 {name}"),
        };
        let handle = LogFileReader::open(OpenLogRequest {
            location: node.location.clone(),
            label: node.label.clone(),
            default_encoding: "UTF-8".into(),
        })
        .unwrap();
        let lines = handle.lines(0, handle.line_count()).unwrap();
        assert!(
            lines
                .iter()
                .map(|line| line.text.as_str())
                .eq(expected.lines())
        );
        targets.push(search_target(node));
    }
    let mut hits = Vec::new();
    let summary = SearchEngine::search(
        SearchRequest::new(SearchQuery::new("worker".into()), targets, "UTF-8".into()),
        |_| {},
        |batch| hits.extend(batch),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(summary.errors.is_empty());
    assert_eq!(summary.scanned_files, 4);
    assert_eq!(hits.len(), 4);
    assert!(
        hits.iter()
            .all(|hit| hit.line_number == 0 && hit.line_text.contains("worker"))
    );

    check_analysis(&app, &runtime_ids, &jstack_ids, 2);
    let scope = prepare_agent_source_scope(
        &app.source_registry,
        app.config.ai.clone(),
        &workspace.root,
        "UTF-8",
    )
    .unwrap();
    check_agent_reads(scope).await;
    drop(workspace.lease);
    fs::remove_dir_all(workspace.root).unwrap();
}

/// 未点开的 ZIP 日志应可直接搜索和分析，助手准备工作目录时才解压其余文件。
#[tokio::test]
async fn lazy_zip_search_and_analysis_prepare_only_requested_paths_before_agent_reads() {
    let dir = temporary_test_dir("log-pipeline-lazy");
    let mut app =
        ArgusApp::new_with_config_manager(ConfigManager::new(dir.path().join("settings.toml")));
    let (_, zip_path) = create_inputs(
        dir.path(),
        &[
            ("service/search.log", "start\nworker running\n"),
            ("service/other.log", "剩余日志\n"),
        ],
    );
    let (workspace, scan) =
        try_load_zip(&[zip_path], &app.config.loader, &CancellationToken::new())
            .unwrap()
            .expect("无加密和嵌套的多文件 ZIP 应按需加载");
    assert!(app.apply_load_report(scan));
    let node = |name: &str| {
        app.source_registry
            .tree_order_source_ids()
            .iter()
            .filter_map(|&id| app.source_registry.node(id))
            .find(|node| node.label == name)
            .unwrap()
    };
    let search = node("search.log");
    let other = node("other.log");
    let runtime = node(RUNTIME_NAME);
    let thread = node(JSTACK_NAME);
    for file in [search, other, runtime, thread] {
        assert!(!file.location.path().exists());
    }
    let mut hits = Vec::new();
    let summary = SearchEngine::search(
        SearchRequest::new(
            SearchQuery::new("worker".into()),
            vec![search_target(search)],
            "UTF-8".into(),
        ),
        |_| {},
        |batch| hits.extend(batch),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(summary.errors.is_empty());
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].line_number, 1);
    assert_eq!(hits[0].line_text, "worker running");
    assert!(search.location.path().is_file());
    for file in [other, runtime, thread] {
        assert!(!file.location.path().exists());
    }
    check_analysis(&app, &[node("runtime").id], &[node("threads").id], 1);
    assert!(runtime.location.path().is_file());
    assert!(thread.location.path().is_file());
    let scope = prepare_agent_source_scope(
        &app.source_registry,
        app.config.ai.clone(),
        &workspace.root,
        "UTF-8",
    )
    .unwrap();
    assert!(!other.location.path().exists());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(scope.prepare_workspace(&cancelled).is_err());
    assert!(!other.location.path().exists());
    check_agent_reads(scope).await;
    assert_eq!(
        fs::read_to_string(other.location.path()).unwrap(),
        "剩余日志\n"
    );
    drop(app);
    drop(workspace.lease);
    fs::remove_dir_all(workspace.root).unwrap();
}

/// 目录分析须在解压之前筛选后缀，并把校验失败归到对应成员，不能丢弃同目录的有效日志。
#[test]
fn zip_directory_analysis_filters_before_extraction_and_isolates_bad_members() {
    const BAD_RUNTIME: &str = "100&tester&_api_failed&1782368843095&0&0.log";
    const BAD_THREAD: &str = "bad.dump";
    let dir = temporary_test_dir("log-pipeline-zip-analysis");
    let mut app =
        ArgusApp::new_with_config_manager(ConfigManager::new(dir.path().join("settings.toml")));
    let broken_runtime = format!("runtime/{BAD_RUNTIME}");
    let broken_thread = format!("threads/{BAD_THREAD}");
    let (_, zip_path) = create_inputs(
        dir.path(),
        &[
            (&broken_runtime, RUNTIME_TEXT),
            (&broken_thread, JSTACK_TEXT),
            ("runtime/ignore.txt", RUNTIME_TEXT),
            ("threads/ignore.dat", JSTACK_TEXT),
        ],
    );
    // 只破坏两个候选成员的 CRC，保留中央目录结构和其他成员的有效正文。
    const CENTRAL_CRC_OFFSET: usize = 16;
    let mut bytes = fs::read(&zip_path).unwrap();
    let archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    let offsets = [broken_runtime, broken_thread].map(|path| {
        let index = archive.index_for_name(&path).unwrap();
        archive.by_index_data(index).unwrap().central_header_start() as usize + CENTRAL_CRC_OFFSET
    });
    drop(archive);
    for offset in offsets {
        bytes[offset] ^= 1;
    }
    fs::write(&zip_path, bytes).unwrap();
    let (workspace, scan) =
        try_load_zip(&[zip_path], &app.config.loader, &CancellationToken::new())
            .unwrap()
            .unwrap();
    assert!(app.apply_load_report(scan));
    let node = |name: &str| {
        app.source_registry
            .tree_order_source_ids()
            .iter()
            .filter_map(|&id| app.source_registry.node(id))
            .find(|node| node.label == name)
            .unwrap()
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let runtime = analyze_runtime_targets(
        app.runtime_targets_from_source_ids(&[node("runtime").id]),
        "UTF-8".into(),
        app.config.loader.clone(),
        cancel.clone(),
    );
    assert_eq!(runtime.total_files, 2);
    assert_eq!(runtime.request_count(), 1);
    assert_eq!(runtime.requests[0].request_path, "/api/jobs");
    assert_eq!(runtime.skipped_count(), 1);
    assert_eq!(runtime.skipped_files[0].label, BAD_RUNTIME);
    assert!(node(RUNTIME_NAME).location.path().is_file());
    assert!(!node(JSTACK_NAME).location.path().exists());

    let jstack = analyze_jstack_targets(
        app.jstack_targets_from_source_ids(&[node("threads").id]),
        "UTF-8".into(),
        app.config.loader.clone(),
        cancel,
    );
    assert_eq!(jstack.total_files, 2);
    assert_eq!(jstack.snapshot_count(), 1);
    assert_eq!(jstack.snapshots[0].label, JSTACK_NAME);
    assert_eq!(jstack.skipped_count(), 1);
    assert_eq!(jstack.skipped_snapshots[0].label, BAD_THREAD);
    let range = jstack.log_range.unwrap();
    assert_eq!(range.first_label, BAD_THREAD);
    assert_eq!(range.last_label, JSTACK_NAME);
    assert!(node(JSTACK_NAME).location.path().is_file());
    for name in [BAD_RUNTIME, BAD_THREAD, "ignore.txt", "ignore.dat"] {
        assert!(
            !node(name).location.path().exists(),
            "{name} 不应发布到工作区"
        );
    }
    drop(app);
    drop(workspace.lease);
    fs::remove_dir_all(workspace.root).unwrap();
}

/// 通过真实加载入口验证文件尚未解压时菜单可以另存，打开其他节点不提前读取其余成员。
#[gpui::test]
fn picker_opens_and_exports_cold_members_independently(cx: &mut gpui::TestAppContext) {
    use gpui::AppContext;
    let dir = temporary_test_dir("zip-app-open");
    let (_, zip_path) = create_inputs(dir.path(), &[("export.log", "exported\n")]);
    let app = cx.new(|_| {
        ArgusApp::new_with_config_manager(ConfigManager::new(dir.path().join("settings.toml")))
    });
    app.update(cx, |app, app_cx| {
        assert!(app.load_sources_from_paths(
            vec![zip_path],
            super::ExternalSourceTrigger::SourcePicker,
            app_cx
        ));
    });
    cx.run_until_parked();
    let unread = app.update(cx, |app, app_cx| {
        assert!(!app.is_source_loading);
        assert!(
            app.placeholder_notice.contains("使用时解压"),
            "{}",
            app.placeholder_notice
        );
        let member = |name: &str| {
            app.source_registry
                .tree_order_source_ids()
                .iter()
                .filter_map(|id| app.source_registry.node(*id))
                .find(|node| node.label == name)
                .unwrap()
                .clone()
        };
        let export = member("export.log");
        let opened = member(JSTACK_NAME);
        let other = member(RUNTIME_NAME);
        assert!(app.source_is_exportable_file(export.id));
        assert!(!export.location.path().exists());
        assert!(!opened.location.path().exists());
        app.start_source_export(export.location, dir.path().to_owned(), export.label, app_cx);
        app.select_source(opened.id);
        app.request_open_log_content(opened.id, app_cx);
        other.location.path().to_owned()
    });
    cx.run_until_parked();
    app.update(cx, |app, _| {
        assert_eq!(
            fs::read_to_string(dir.path().join("export.log")).unwrap(),
            "exported\n"
        );
        let reader = app.active_log_handle().unwrap();
        assert_eq!(reader.line_count(), 2);
        assert_eq!(
            reader.lines(0, 1).unwrap()[0].text,
            JSTACK_TEXT.lines().next().unwrap()
        );
        assert!(!unread.exists());
        app.prepare_to_close();
    });
}
