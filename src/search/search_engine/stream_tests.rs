//! 验证顺序全文搜索与逐行阅读的行号、进度和取消语义。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use super::*;
use crate::config::paths::temporary_test_dir;
use crate::log_io::log_file_reader::LARGE_LOG_THRESHOLD_BYTES;

/// 为不同来源分配独立标识，便于区分搜索结果所属文件。
fn search_target(path: &Path, id: usize) -> SearchTarget {
    SearchTarget {
        source_id: SourceId(id),
        label: path.file_name().unwrap().to_string_lossy().into_owned(),
        path: path.display().to_string(),
        location: SourceLocation::LocalPath(path.to_path_buf()),
    }
}

/// 超过分页阈值时，应在总行数未知时回报进度，且文件间的错误不影响后续搜索。
#[test]
fn streaming_search_reports_progress_and_continues_after_file_errors() {
    let dir = temporary_test_dir("search-stream");
    let large = dir.path().join("large.log");
    let small = dir.path().join("small.log");
    let mut writer = BufWriter::new(File::create(&large).unwrap());
    writer.write_all(b"ERROR 17\r\n").unwrap();
    let mut filler = vec![b'x'; LARGE_LOG_THRESHOLD_BYTES as usize / SEARCH_LINE_CHUNK_SIZE];
    filler.push(b'\n');
    for _ in 0..SEARCH_LINE_CHUNK_SIZE {
        writer.write_all(&filler).unwrap();
    }
    writer.write_all("\r超时 Error 42".as_bytes()).unwrap();
    writer.flush().unwrap();
    drop(writer);
    fs::write(&small, "error 7\n").unwrap();
    let request = SearchRequest::with_queries(
        vec![
            SearchQuery::new("error".into()),
            SearchQuery {
                keyword: r"[0-9]+".into(),
                case_sensitive: true,
                regex_enabled: true,
            },
        ],
        vec![
            search_target(&large, 1),
            search_target(&dir.path().join("missing.log"), 2),
            search_target(&small, 3),
        ],
        "UTF-8".into(),
    );
    let mut updates = Vec::new();
    let mut results = Vec::new();
    let summary = SearchEngine::search(
        request,
        |progress| updates.push(progress),
        |batch| results.extend(batch),
        Arc::new(AtomicBool::new(false)),
    );

    let large_lines = SEARCH_LINE_CHUNK_SIZE + 3;
    assert_eq!(summary.scanned_files, 3);
    assert_eq!(summary.errors.len(), 1);
    assert!(summary.errors[0].contains("missing.log"));
    assert_eq!(summary.scanned_lines, large_lines + 1);
    assert_eq!(
        summary.scanned_bytes,
        large.metadata().unwrap().len() + small.metadata().unwrap().len()
    );
    assert_eq!(summary.matched_results, 3);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].line_number, 0);
    assert_eq!(results[1].source_id, SourceId(1));
    assert_eq!(results[1].line_number, large_lines - 1);
    assert_eq!(results[1].line_text, "超时 Error 42");
    assert_eq!(results[1].match_ranges, vec![7..12, 13..15]);
    assert_eq!(results[1].matched_keywords, ["error", "[0-9]+"]);
    assert_eq!(results[2].source_id, SourceId(3));
    assert_eq!(results[2].line_number, 0);
    assert!(updates.iter().any(|progress| {
        progress.scanned_lines == SEARCH_LINE_CHUNK_SIZE
            && progress.total_lines == 0
            && progress.label(SearchScope::CurrentFile)
                == format!("已扫描 {SEARCH_LINE_CHUNK_SIZE} 行")
    }));
    assert!(
        updates
            .iter()
            .any(|progress| { progress.scanned_files == 1 && progress.total_lines == large_lines })
    );
    assert!(updates.iter().any(|progress| {
        progress.scanned_files == 2 && progress.label(SearchScope::CurrentFile) == "行进度 0/1"
    }));
    assert_eq!(
        updates.last().unwrap().label(SearchScope::Directory),
        "文件进度 3/3"
    );
}

/// UTF-16 日志也应在首批结果回调中响应取消，不再读后续行或把取消归为文件失败。
#[test]
fn cancelling_from_the_first_result_batch_stops_the_scan() {
    let dir = temporary_test_dir("search-cancel");
    let path = dir.path().join("large.log");
    let mut file = File::create(&path).unwrap();
    let rows = "错误\r\n".repeat(SEARCH_RESULT_BATCH_SIZE + 1);
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(rows.encode_utf16().flat_map(u16::to_le_bytes));
    file.write_all(&bytes).unwrap();
    file.set_len(LARGE_LOG_THRESHOLD_BYTES + 1).unwrap();
    drop(file);
    let cancel = Arc::new(AtomicBool::new(false));
    let request = SearchRequest::new(
        SearchQuery::new("错误".into()),
        vec![
            search_target(&path, 1),
            search_target(&dir.path().join("missing.log"), 2),
        ],
        "UTF-8".into(),
    );
    let mut batches = Vec::new();
    let summary = SearchEngine::search(
        request,
        |_| {},
        |batch| {
            assert_eq!(batch[0].line_text, "错误");
            batches.push(batch.len());
            cancel.store(true, Ordering::Relaxed);
        },
        Arc::clone(&cancel),
    );
    assert!(summary.was_cancelled);
    assert!(summary.errors.is_empty());
    assert_eq!(summary.scanned_files, 0);
    assert_eq!(summary.scanned_lines, SEARCH_RESULT_BATCH_SIZE);
    assert_eq!(summary.matched_results, SEARCH_RESULT_BATCH_SIZE);
    assert_eq!(batches, [SEARCH_RESULT_BATCH_SIZE]);
}
