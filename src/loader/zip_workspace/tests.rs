//! 从来源树进入真实的按需解压路径，验证快照、临时文件和同成员并发发布的边界。

use super::*;
use crate::config::paths::isolated_test_dir;
use crate::loader::workspace::{PREFIX_BYTES, PREVIEW_THRESHOLD_BYTES};
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// 使用真实的压缩成员，长度略高于首屏阈值，确保回调执行时仍有未处理内容。
fn load_package(corrupt: bool) -> (MaterializedWorkspace, Arc<ZipWorkspace>, PathBuf) {
    let folder = isolated_test_dir("lazy-zip");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("logs.zip");
    let mut writer = ZipWriter::new(fs::File::create(&path).unwrap());
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    writer.start_file("selected.log", options).unwrap();
    writer
        .write_all(&vec![b'x'; PREVIEW_THRESHOLD_BYTES as usize + 1])
        .unwrap();
    writer.start_file("other.log", options).unwrap();
    writer.write_all(b"original").unwrap();
    writer.finish().unwrap();
    if corrupt {
        // 只损坏首个条目的 CRC，确保目录仍可用，直到读完正文才报告错误。
        const CENTRAL_CRC_OFFSET: usize = 16;
        let mut bytes = fs::read(&path).unwrap();
        let start = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        bytes[start + CENTRAL_CRC_OFFSET] ^= 1;
        fs::write(&path, bytes).unwrap();
    }
    let (workspace, scan) = try_load_zip(
        std::slice::from_ref(&path),
        &LoaderConfig::default(),
        &CancellationToken::new(),
    )
    .unwrap()
    .unwrap();
    let root = scan.registry.node(scan.registry.root_ids()[0]).unwrap();
    let SourceLocation::Zip {
        workspace: package, ..
    } = &root.location
    else {
        panic!("多文件 ZIP 应保留按需解压快照");
    };
    assert_eq!(workspace.materialized_files, 0);
    assert_eq!(fs::read_dir(&workspace.roots[0].path).unwrap().count(), 0);
    (workspace, package.clone(), path)
}

#[test]
fn cancelled_or_rejected_preview_leaves_no_file_and_allows_retry() {
    let (workspace, package, _) = load_package(false);
    let root = &workspace.roots[0].path;
    let selected = root.join("selected.log");
    let cancelled = CancellationToken::new();
    let result = package.prepare_file(&selected, &|| cancelled.is_cancelled(), &mut |prefix| {
        assert_eq!(prefix.len(), PREFIX_BYTES);
        assert!(!selected.exists());
        cancelled.cancel();
        Ok(())
    });
    assert!(cancelled.is_cancelled());
    assert!(result.is_err());
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    let result = package.prepare_file(&selected, &|| false, &mut |_| {
        anyhow::bail!("预览接收端关闭")
    });
    assert!(format!("{:#}", result.unwrap_err()).contains("预览接收端关闭"));
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    package.prepare(&selected, &|| false).unwrap();
    assert_eq!(
        fs::metadata(&selected).unwrap().len(),
        PREVIEW_THRESHOLD_BYTES + 1
    );
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    fs::remove_dir_all(workspace.root).unwrap();
}

#[test]
fn corrupt_member_does_not_publish_or_block_its_sibling() {
    let (workspace, package, _) = load_package(true);
    let root = &workspace.roots[0].path;
    let selected = root.join("selected.log");
    let mut saw_preview = false;
    let result = package.prepare_file(&selected, &|| false, &mut |_| {
        saw_preview = true;
        Ok(())
    });
    assert!(saw_preview);
    assert!(result.is_err());
    assert!(package.prepare(&selected, &|| false).is_err());
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    let other = root.join("other.log");
    package.prepare(&other, &|| false).unwrap();
    assert_eq!(fs::read(other).unwrap(), b"original");
    fs::remove_dir_all(workspace.root).unwrap();
}

/// 模拟一位消费者持锁解压，另一个读取任务在等待时取消，不能等前者解压完才退出。
#[test]
fn waiting_reader_can_cancel_without_interrupting_the_producer() {
    let (workspace, package, _) = load_package(false);
    let selected = workspace.roots[0].path.join("selected.log");
    let guard = package.members[&selected].published.lock();
    let checks = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiting = || package.prepare(&selected, &|| checks.fetch_add(1, Ordering::Relaxed) > 0);
        scope.spawn(move || sender.send(waiting()).unwrap());
        let result = receiver.recv_timeout(Duration::from_secs(5));
        drop(guard);
        assert!(result.unwrap().unwrap_err().to_string().contains("取消"));
    });
    assert!(!selected.exists());
    package.prepare(&selected, &|| false).unwrap();
    assert!(selected.is_file());
    drop(workspace.lease);
    fs::remove_dir_all(workspace.root).unwrap();
}

#[test]
fn concurrent_reads_publish_one_copy_and_reuse_one_snapshot_after_source_replacement() {
    let (workspace, package, source) = load_package(false);
    let root = &workspace.roots[0].path;
    let selected = root.join("selected.log");
    fs::remove_file(&source).unwrap();
    fs::write(&source, b"replacement").unwrap();
    const READERS: usize = 4;
    let start = Barrier::new(READERS);
    let previews = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..READERS {
            scope.spawn(|| {
                start.wait();
                package
                    .prepare_file(&selected, &|| false, &mut |prefix| {
                        assert_eq!(prefix, vec![b'x'; PREFIX_BYTES]);
                        previews.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(
                    fs::metadata(&selected).unwrap().len(),
                    PREVIEW_THRESHOLD_BYTES + 1
                );
            });
        }
    });
    assert_eq!(previews.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    assert_eq!(
        fs::read(selected).unwrap(),
        vec![b'x'; PREVIEW_THRESHOLD_BYTES as usize + 1]
    );
    let other = root.join("other.log");
    package.prepare(&other, &|| false).unwrap();
    assert_eq!(fs::read(other).unwrap(), b"original");
    fs::remove_dir_all(workspace.root).unwrap();
}

/// 文件名清洗后才暴露的归档交给完整加载器，改名归档在首次读取时拒绝发布。
#[test]
fn renamed_archives_are_never_published_as_logs() {
    let directory = crate::config::paths::temporary_test_dir("lazy-renamed");
    for member in ["inner.zip. ", "dump.log"] {
        let path = directory.path().join("logs.zip");
        let mut writer = ZipWriter::new(fs::File::create(&path).unwrap());
        writer
            .start_file(member, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"PK\x03\x04").unwrap();
        writer
            .start_file("second.log", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"ok").unwrap();
        writer.finish().unwrap();
        let result =
            try_load_zip(&[path], &LoaderConfig::default(), &CancellationToken::new()).unwrap();
        if member == "inner.zip. " {
            assert!(result.is_none());
            continue;
        }
        let (workspace, scan) = result.unwrap();
        let location = &scan
            .registry
            .tree_order_source_ids()
            .iter()
            .filter_map(|id| scan.registry.node(*id))
            .find(|node| node.label == member)
            .unwrap()
            .location;
        let error = location.prepare(&|| false).unwrap_err();
        assert!(format!("{error:#}").contains("未展开"));
        assert!(!location.path().exists());
        drop(workspace.lease);
        fs::remove_dir_all(workspace.root).unwrap();
    }
}
