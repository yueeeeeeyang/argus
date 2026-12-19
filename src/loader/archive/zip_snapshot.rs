//! 多文件 ZIP 的只读快照。只复制压缩后的原包，条目首次使用时才解码。

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use tokio_util::sync::CancellationToken;
use zip::read::ZipArchiveMetadata;
use zip::{ZipArchive, ZipReadOptions};

use super::adapter::ArchiveEntryInfo;
use super::detector::detect_archive_format_by_name;
use super::zip_adapter::{stream_open_zip_file, zip_entry_path};

/// 复制和解压均按块检查取消，内存用量与单个成员的声明大小无关。
const BUFFER_BYTES: usize = 64 * 1024;

/// 条目顺序与该目录严格对应，不复用其他文件的偏移。
type Catalogue = (Arc<ZipArchiveMetadata>, Vec<ArchiveEntryInfo>);

/// 私有压缩文件及其完整中央目录共享生命周期，最后一个使用者释放匿名文件。
#[derive(Clone, Debug)]
pub(crate) struct ZipSnapshot {
    file: Arc<File>,
    length: u64,
    directory: Arc<ZipArchiveMetadata>,
    entries: Arc<[ArchiveEntryInfo]>,
}

impl ZipSnapshot {
    /// 为普通多文件 ZIP 建立快照。不适用时返回空值走完整加载；复制、解析或取消失败直接报错。
    pub(crate) fn open(path: &Path, cancellation: &CancellationToken) -> Result<Option<Self>> {
        let cancelled = || cancellation.is_cancelled();
        check_cancelled(&cancelled)?;
        let mut source =
            File::open(path).with_context(|| format!("无法打开 ZIP 压缩包：{}", path.display()))?;
        let before = source.metadata()?;
        let length = before.len();
        // 只读中央目录判定适用性。单文件、加密和嵌套包不为此次探测额外复制正文。
        if catalogue(&source, length, &cancelled)?.is_none() {
            return Ok(None);
        }
        source.rewind()?;
        let mut file = tempfile::tempfile().context("无法创建 ZIP 临时快照")?;
        let mut buffer = vec![0; BUFFER_BYTES];
        let mut remaining = length;
        while remaining > 0 {
            check_cancelled(&cancelled)?;
            let count = remaining.min(BUFFER_BYTES as u64) as usize;
            source
                .read_exact(&mut buffer[..count])
                .context("读取 ZIP 快照时源文件提前结束")?;
            file.write_all(&buffer[..count])
                .context("无法写入 ZIP 快照")?;
            remaining -= count as u64;
        }
        check_cancelled(&cancelled)?;
        let after = source.metadata()?;
        ensure!(
            length == after.len() && before.modified()? == after.modified()?,
            "ZIP 在读取期间发生变化，请重新加载"
        );

        // 只信任私有文件上的目录和偏移，不能用预检时的索引去打开复制期间可能被替换的字节。
        let (directory, entries) = catalogue(&file, length, &cancelled)?
            .context("ZIP 目录在读取期间发生变化，请重新加载")?;
        Ok(Some(Self {
            file: Arc::new(file),
            length,
            directory,
            entries: entries.into(),
        }))
    }

    /// 返回与中央目录序号一一对应的条目；目录同样占据自己的序号。
    pub(crate) fn entries(&self) -> &[ArchiveEntryInfo] {
        &self.entries
    }

    /// 解压指定序号的普通文件。返回成功前输出仍可能因取消、长度或 CRC 检查失败而失效。
    pub(crate) fn extract(
        &self,
        index: usize,
        output: &mut dyn Write,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        let entry = self.entries.get(index).context("ZIP 条目序号越界")?;
        ensure!(!entry.is_dir, "不能读取 ZIP 目录：{}", entry.path);
        let mut cursor = SnapshotReader::new(&self.file, self.length, cancelled);
        let mut reader = self
            .directory
            .entry(index)?
            .with_reader(&mut cursor, ZipReadOptions::new())
            .with_context(|| format!("无法打开 ZIP 条目：{}", entry.path))?;
        let mut buffer = vec![0; BUFFER_BYTES];
        stream_open_zip_file(
            &mut reader,
            &entry.path,
            "工作区快照",
            &mut buffer,
            &mut |chunk| {
                // 输出端可能用 Interrupted 表达取消，不能让 write_all 自动重试。
                let mut pending = chunk;
                while !pending.is_empty() {
                    check_cancelled(cancelled)?;
                    let count = output.write(pending).context("无法写入 ZIP 条目")?;
                    ensure!(count > 0, "ZIP 条目写入未取得进展");
                    pending = &pending[count..];
                }
                Ok(())
            },
        )?;
        check_cancelled(cancelled)?;
        Ok(())
    }
}

/// 不检查各本地文件头或读取正文，避免仅展示树就访问每个成员的内容。
fn catalogue(file: &File, length: u64, cancelled: &dyn Fn() -> bool) -> Result<Option<Catalogue>> {
    let cursor = SnapshotReader::new(file, length, cancelled);
    let archive = ZipArchive::new(BufReader::with_capacity(BUFFER_BYTES, cursor))
        .context("无法解析 ZIP 中央目录")?;
    let directory = archive.metadata();
    if directory.len() < 2 || directory.has_duplicate_names() {
        return Ok(None);
    }
    let mut files = 0;
    let mut entries = Vec::with_capacity(directory.len());
    for index in 0..directory.len() {
        check_cancelled(cancelled)?;
        let entry = directory.entry(index)?;
        if entry.encrypted() || entry.is_symlink() {
            return Ok(None);
        }
        let path = zip_entry_path(entry.name(), entry.name_raw());
        if path.is_empty() || (!entry.is_dir() && detect_archive_format_by_name(&path).is_some()) {
            return Ok(None);
        }
        if entry.is_file() {
            files += 1;
        }
        entries.push(ArchiveEntryInfo {
            path,
            is_dir: entry.is_dir(),
            unpacked_size: entry.is_file().then_some(entry.size()),
        });
    }
    Ok((files >= 2).then_some((directory, entries)))
}

/// 文件句柄克隆可能共享系统游标。显式位置读取让多个解压任务独立定位，不需要全包互斥锁。
struct SnapshotReader<'a> {
    file: &'a File,
    length: u64,
    position: u64,
    cancelled: &'a dyn Fn() -> bool,
}

impl<'a> SnapshotReader<'a> {
    fn new(file: &'a File, length: u64, cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            file,
            length,
            position: 0,
            cancelled,
        }
    }
}

impl Read for SnapshotReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        check_cancelled(self.cancelled)?;
        let count = self
            .length
            .saturating_sub(self.position)
            .min(bytes.len() as u64) as usize;
        if count == 0 {
            return Ok(0);
        }
        #[cfg(unix)]
        let read =
            std::os::unix::fs::FileExt::read_at(self.file, &mut bytes[..count], self.position)?;
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(
            self.file,
            &mut bytes[..count],
            self.position,
        )?;
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for SnapshotReader<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "ZIP 文件偏移越界"))?;
        Ok(self.position)
    }
}

/// 解码器可能会反复重试 Interrupted，取消用独立错误直接上抛。
fn check_cancelled(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::other("已取消 ZIP 读取"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::paths::isolated_test_dir;
    use std::fs;
    use zip::write::SimpleFileOptions;
    use zip::{AesMode, CompressionMethod, ZipWriter};

    /// Stored 让损坏测试能只改一个成员的数据字节，保持中央目录和同包其他成员完整。
    fn archive(entries: &[(&str, &[u8])]) -> std::path::PathBuf {
        let root = isolated_test_dir("zip-snapshot");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("logs.zip");
        let mut writer = ZipWriter::new(File::create(&path).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, bytes) in entries {
            if name.ends_with('/') {
                writer.add_directory(*name, options).unwrap();
            } else {
                writer.start_file(*name, options).unwrap();
                writer.write_all(bytes).unwrap();
            }
        }
        writer.finish().unwrap();
        path
    }

    #[test]
    fn snapshot_reads_independent_entries_concurrently_after_source_changes() {
        let first = vec![b'a'; BUFFER_BYTES * 3 + 1];
        let second = vec![b'b'; BUFFER_BYTES * 2];
        let path = archive(&[("logs/", b""), ("logs/a.log", &first), ("b.log", &second)]);
        let snapshot = ZipSnapshot::open(&path, &CancellationToken::new())
            .unwrap()
            .unwrap();
        fs::write(&path, b"changed").unwrap();
        assert_eq!(snapshot.entries().len(), 3);
        assert!(snapshot.entries()[0].is_dir);
        assert_eq!(snapshot.entries()[1].path, "logs/a.log");
        assert_eq!(
            snapshot.entries()[2].unpacked_size,
            Some(second.len() as u64)
        );
        for index in [0, 3] {
            assert!(snapshot.extract(index, &mut io::sink(), &|| false).is_err());
        }
        std::thread::scope(|scope| {
            for index in [1, 2, 1, 2] {
                let snapshot = &snapshot;
                let expected = if index == 1 { &first } else { &second };
                scope.spawn(move || {
                    let mut bytes = Vec::new();
                    snapshot.extract(index, &mut bytes, &|| false).unwrap();
                    assert_eq!(&bytes, expected);
                });
            }
        });
    }

    #[test]
    fn unsupported_packages_stay_on_the_complete_loading_path() {
        let cancellation = CancellationToken::new();
        for path in [
            archive(&[("only.log", b"one")]),
            archive(&[("logs/", b""), ("logs/only.log", b"one")]),
            archive(&[("a.log", b"one"), ("inner.ZIP", b"two")]),
            archive(&[("a.log", b"one"), ("b.log.gz", b"two")]),
        ] {
            assert!(ZipSnapshot::open(&path, &cancellation).unwrap().is_none());
        }
        let path = archive(&[]);
        let mut writer = ZipWriter::new(File::create(&path).unwrap());
        writer
            .start_file("open.log", SimpleFileOptions::default())
            .unwrap();
        let generated = uuid::Uuid::new_v4().to_string();
        writer
            .start_file(
                "private.log",
                zip::write::FileOptions::<()>::default()
                    .with_aes_encryption(AesMode::Aes128, &generated),
            )
            .unwrap();
        writer.write_all(b"encrypted").unwrap();
        writer.finish().unwrap();
        assert!(ZipSnapshot::open(&path, &cancellation).unwrap().is_none());
    }

    #[test]
    fn corrupt_payload_and_false_length_fail_only_on_the_selected_entry() {
        let payload = b"checksum-target";
        let path = archive(&[("first.log", payload), ("second.log", b"unchanged")]);
        let original = fs::read(&path).unwrap();
        let payload_start = original
            .windows(payload.len())
            .position(|w| w == payload)
            .unwrap();
        // 中央目录头中未压缩长度位于签名后第 24 字节。
        let length_offset = original
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .unwrap()
            + 24;
        for offset in [payload_start, length_offset] {
            let mut corrupted = original.clone();
            corrupted[offset] += 1;
            fs::write(&path, corrupted).unwrap();
            let snapshot = ZipSnapshot::open(&path, &CancellationToken::new())
                .unwrap()
                .unwrap();
            assert!(snapshot.extract(0, &mut io::sink(), &|| false).is_err());
            let mut bytes = Vec::new();
            snapshot.extract(1, &mut bytes, &|| false).unwrap();
            assert_eq!(bytes, b"unchanged");
        }
    }

    #[test]
    fn cancellation_and_sink_failure_do_not_break_subsequent_reads() {
        struct CancelAfterWrite(CancellationToken);
        impl Write for CancelAfterWrite {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.cancel();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let path = archive(&[
            ("one.log", &vec![b'a'; BUFFER_BYTES * 3]),
            ("empty.log", b""),
        ]);
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        assert!(ZipSnapshot::open(&path, &cancellation).is_err());
        let snapshot = ZipSnapshot::open(&path, &CancellationToken::new())
            .unwrap()
            .unwrap();
        let cancelled = CancellationToken::new();
        let mut partial = CancelAfterWrite(cancelled.clone());
        assert!(
            snapshot
                .extract(0, &mut partial, &|| cancelled.is_cancelled())
                .is_err()
        );
        assert!(cancelled.is_cancelled());
        let mut too_small = &mut [0; 8][..];
        assert!(snapshot.extract(0, &mut too_small, &|| false).is_err());
        snapshot.extract(1, &mut io::sink(), &|| false).unwrap();
        snapshot.extract(0, &mut io::sink(), &|| false).unwrap();
    }
}
