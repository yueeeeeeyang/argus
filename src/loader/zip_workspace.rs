//! 多文件 ZIP 用中央目录建立来源树，只在用户需要的范围内生成工作副本。
//! 目录在发布前创建，延迟任务不得创建目录，以免来源替换后重新生成已清理的工作区。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::archive::detector::{
    ArchiveFormat, detect_archive_format, detect_archive_format_by_name,
};
use super::archive::registry::{HEADER_BYTES, archive_registry};
use super::archive::zip_snapshot::ZipSnapshot;
use super::log_source::PrefixCallback;
use super::workspace::{
    MaterializedRootInfo, PrefixCollector, create_leased_workspace, delete_workspace_best_effort,
    display_label_for_path, sanitize_entry_path, sanitize_label, unique_workspace_root,
};
use super::{
    MaterializedWorkspace, SourceId, SourceKind, SourceLocation, SourceMetadata, SourceRegistry,
    SourceTreeNode, SourceTreeScanResult,
};
use crate::config::LoaderConfig;

/// 等待同一成员的生产者时仍需响应当前消费者的取消，避免中断其他读取。
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(25);

/// 文件名只用于显示和落盘，成员始终由私有快照及其目录序号定位。
#[derive(Debug)]
struct Member {
    ordinal: usize,
    published: Mutex<bool>,
}

#[derive(Debug)]
pub(crate) struct ZipWorkspace {
    snapshot: ZipSnapshot,
    members: BTreeMap<PathBuf, Member>,
}

impl ZipWorkspace {
    /// 目录分析先按路径筛选目标，避免为不相关的成员解压或等待磁盘写入。
    pub(crate) fn files_under<'a>(&'a self, directory: &'a Path) -> impl Iterator<Item = &'a Path> {
        self.members_under(directory)
            .map(|(file, _)| file.as_path())
    }

    /// 路径排序使同一目录下的条目连续，前缀按路径组件比较，避免误收同名前缀的相邻目录。
    fn members_under<'a>(
        &'a self,
        directory: &'a Path,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a Member)> {
        self.members
            .range(directory.to_owned()..)
            .take_while(move |(file, _)| file.starts_with(directory))
    }

    /// 阅读和搜索只准备一个成员，助手则需等待授权范围内所有成员准备成功。
    pub(crate) fn prepare(&self, path: &Path, cancelled: &dyn Fn() -> bool) -> Result<()> {
        if let Some(member) = self.members.get(path) {
            return self.extract(path, member, cancelled, None);
        }
        ensure!(path.is_dir(), "ZIP 工作目录已失效：{}", path.display());
        for (file, member) in self.members_under(path) {
            self.extract(file, member, cancelled, None)?;
        }
        Ok(())
    }

    /// 打开大成员时可从同一次解压取得首屏。缓存命中后由读取器从正式文件提供预览。
    pub(crate) fn prepare_file(
        &self,
        path: &Path,
        cancelled: &dyn Fn() -> bool,
        preview: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let member = self.members.get(path).context("未找到 ZIP 文件成员")?;
        self.extract(path, member, cancelled, Some(preview))
    }

    /// 同一成员只允许一个生产者，其他成员可独立读取。临时文件始终在校验之后原子发布。
    fn extract(
        &self,
        path: &Path,
        member: &Member,
        cancelled: &dyn Fn() -> bool,
        preview: Option<&mut PrefixCallback<'_>>,
    ) -> Result<()> {
        let mut ready = loop {
            ensure!(!cancelled(), "ZIP 解压已取消");
            if let Some(guard) = member.published.try_lock_for(CANCEL_CHECK_INTERVAL) {
                break guard;
            }
        };
        ensure!(!cancelled(), "ZIP 解压已取消");
        let size = self.snapshot.entries()[member.ordinal]
            .unpacked_size
            .context("缺少 ZIP 文件大小")?;
        if *ready {
            let metadata = path
                .symlink_metadata()
                .with_context(|| format!("读取 ZIP 工作副本失败：{}", path.display()))?;
            ensure!(
                metadata.is_file() && metadata.len() == size,
                "ZIP 工作副本已改变：{}",
                path.display()
            );
            return Ok(());
        }
        let parent = path.parent().context("ZIP 工作副本缺少父目录")?;
        let mut temporary =
            tempfile::NamedTempFile::new_in(parent).context("无法创建 ZIP 临时文件")?;
        let mut output = MemberOutput {
            file: temporary.as_file_mut(),
            remaining: size,
            header: Vec::with_capacity(HEADER_BYTES),
            preview: PrefixCollector::new(preview, size),
        };
        self.snapshot
            .extract(member.ordinal, &mut output, cancelled)
            .with_context(|| format!("读取 ZIP 成员失败：{}", path.display()))?;
        ensure!(output.remaining == 0, "ZIP 成员内容不完整");
        output.flush()?;
        ensure!(!cancelled(), "ZIP 解压已取消");
        temporary
            .persist_noclobber(path)
            .with_context(|| format!("无法发布 ZIP 文件：{}", path.display()))?;
        *ready = true;
        Ok(())
    }
}

/// 即使归档声明大小失真，也不允许输出超过已经通过单文件预算检查的字节数。
struct MemberOutput<'a, 'b> {
    file: &'a mut fs::File,
    remaining: u64,
    header: Vec<u8>,
    preview: Option<PrefixCollector<&'a mut PrefixCallback<'b>>>,
}

impl Write for MemberOutput<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other("ZIP 成员超过声明大小"));
        }
        let count = self.file.write(bytes)?;
        self.remaining -= count as u64;
        // 与磁盘扫描共用文件头判定。扩展名伪装成日志的归档也不能交给预览、搜索或模型。
        if self.header.len() < HEADER_BYTES {
            let length = count.min(HEADER_BYTES - self.header.len());
            self.header.extend_from_slice(&bytes[..length]);
            if (self.header.len() == HEADER_BYTES || self.remaining == 0)
                && let Some(format) = archive_registry().detect_header(&self.header)
            {
                return Err(io::Error::other(format!(
                    "文件头为未展开的 {} 压缩包",
                    format.label()
                )));
            }
        }
        if let Some(preview) = self.preview.as_mut()
            && let Some((callback, prefix)) = preview.take_prefix(&bytes[..count])
        {
            callback(&prefix).map_err(io::Error::other)?;
        }
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// 只优化可以独立寻址的多文件 ZIP。混合来源、加密、嵌套和路径冲突仍由完整加载器统一处理。
pub(crate) fn try_load_zip(
    paths: &[PathBuf],
    config: &LoaderConfig,
    cancellation: &CancellationToken,
) -> Result<Option<(MaterializedWorkspace, SourceTreeScanResult)>> {
    let [path] = paths else { return Ok(None) };
    if !path.is_file()
        || (!config.follow_symlinks && path.is_symlink())
        || detect_archive_format(path) != Some(ArchiveFormat::Zip)
    {
        return Ok(None);
    }
    let Some(snapshot) = ZipSnapshot::open(path, cancellation)? else {
        return Ok(None);
    };
    let root = unique_workspace_root();
    let directory = root.join(sanitize_label(&display_label_for_path(path)));
    let mut members = BTreeMap::new();
    // 同一目录可能既有显式记录，又由深层路径隐式创建。大小写或文件/目录冲突交给完整加载器处理。
    let mut names: HashMap<String, (PathBuf, bool)> = HashMap::new();
    let mut children: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for (ordinal, entry) in snapshot.entries().iter().enumerate() {
        ensure!(!cancellation.is_cancelled(), "ZIP 目录读取已取消");
        let Some(relative) = sanitize_entry_path(&entry.path) else {
            return Ok(None);
        };
        let target = directory.join(relative);
        if !entry.is_dir {
            if detect_archive_format_by_name(&target.to_string_lossy()).is_some()
                || entry
                    .unpacked_size
                    .is_none_or(|n| n > config.max_log_size_bytes())
            {
                return Ok(None);
            }
            members.insert(
                target.clone(),
                Member {
                    ordinal,
                    published: Mutex::new(false),
                },
            );
        }
        for item in target.ancestors().take_while(|p| *p != directory) {
            let is_directory = entry.is_dir || item != target;
            let key = item.to_string_lossy().to_lowercase();
            if let Some((existing, was_directory)) = names.get(&key) {
                if !is_directory || !*was_directory || existing != item {
                    return Ok(None);
                }
                break;
            }
            names.insert(key, (item.to_owned(), is_directory));
            children
                .entry(item.parent().context("ZIP 路径无法解析")?.to_owned())
                .or_default()
                .push(item.to_owned());
        }
    }
    let workspace = Arc::new(ZipWorkspace { snapshot, members });
    let lease = create_leased_workspace(&root)?;
    let registry = match workspace.registry(&directory, children, cancellation) {
        Ok(registry) => registry,
        Err(error) => {
            drop(lease);
            delete_workspace_best_effort(root);
            return Err(error);
        }
    };
    Ok(Some((
        MaterializedWorkspace {
            root,
            lease,
            roots: vec![MaterializedRootInfo { path: directory }],
            password_pending: Vec::new(),
            warnings: Vec::new(),
            materialized_files: 0,
        },
        SourceTreeScanResult {
            registry,
            warnings: Vec::new(),
        },
    )))
}

impl ZipWorkspace {
    /// 用显式栈按目录优先、名称升序构造与磁盘扫描相同的树序，无需创建空文件占位。
    fn registry(
        self: &Arc<Self>,
        root: &Path,
        mut children: HashMap<PathBuf, Vec<PathBuf>>,
        cancellation: &CancellationToken,
    ) -> Result<SourceRegistry> {
        let mut stack = vec![(root.to_owned(), None, 0)];
        let mut nodes = Vec::new();
        while let Some((path, parent_id, depth)) = stack.pop() {
            ensure!(!cancellation.is_cancelled(), "ZIP 目录读取已取消");
            let id = SourceId(nodes.len() + 1);
            let (kind, size) = if let Some(member) = self.members.get(&path) {
                (
                    SourceKind::LogFile,
                    self.snapshot.entries()[member.ordinal].unpacked_size,
                )
            } else {
                fs::create_dir(&path)
                    .with_context(|| format!("无法创建 ZIP 目录：{}", path.display()))?;
                let mut entries = children.remove(&path).unwrap_or_default();
                entries.sort_by_cached_key(|p| {
                    (
                        self.members.contains_key(p),
                        crate::utils::path::display_name(p).to_lowercase(),
                    )
                });
                stack.extend(
                    entries
                        .into_iter()
                        .rev()
                        .map(|child| (child, Some(id), depth + 1)),
                );
                (SourceKind::Directory, None)
            };
            nodes.push(SourceTreeNode {
                id,
                parent_id,
                depth,
                label: crate::utils::path::display_name(&path),
                kind,
                location: SourceLocation::Zip {
                    path,
                    workspace: self.clone(),
                },
                metadata: SourceMetadata {
                    size,
                    children_loaded: true,
                    ..Default::default()
                },
                selected: false,
                expanded: false,
            });
        }
        Ok(SourceRegistry::from_ordered_nodes(nodes))
    }
}

#[cfg(test)]
mod tests;
