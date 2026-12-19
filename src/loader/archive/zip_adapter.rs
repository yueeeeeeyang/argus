//! 文件职责：实现 ZIP 压缩包条目枚举适配器。
//! 创建日期：2026-06-09
//! 修改日期：2026-10-28
//! 作者：Argus 开发团队
//! 主要功能：打开 ZIP、枚举条目元信息，并按条目读取或流式输出日志内容。

use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use zip::ZipArchive;
use zip::result::ZipError;

use crate::loader::archive::adapter::{
    ArchiveAdapter, ArchiveCapabilities, ArchiveEntryConsumer, ArchiveEntryInfo,
    ArchiveEntrySession,
};
use crate::loader::archive::detector::ArchiveFormat;
use crate::loader::archive::password::ArchivePasswordError;
use crate::utils::path::normalize_archive_entry_path;

/// ZIP 适配器，支持目录枚举与按条目流式读取。
#[derive(Debug, Default)]
pub(crate) struct ZipArchiveAdapter;

impl ArchiveAdapter for ZipArchiveAdapter {
    /// 声明 ZIP 格式的识别规则和可用能力。
    fn capabilities(&self) -> ArchiveCapabilities {
        ArchiveCapabilities {
            format: ArchiveFormat::Zip,
            label: "ZIP",
            extensions: &[".zip"],
            supports_header_detection: true,
            supports_listing: true,
            supports_entry_reading: true,
            supports_nested_archives: true,
        }
    }

    /// ZIP 文件头包含本地文件头、空归档和跨段描述符等常见签名。
    fn matches_header(&self, sample: &[u8]) -> bool {
        sample.starts_with(b"PK\x03\x04")
            || sample.starts_with(b"PK\x05\x06")
            || sample.starts_with(b"PK\x07\x08")
    }

    /// 枚举 ZIP 条目并转换为统一条目模型。
    fn list_entries(&self, path: &Path, password: Option<&str>) -> Result<Vec<ArchiveEntryInfo>> {
        let file =
            File::open(path).with_context(|| format!("无法打开 ZIP 压缩包：{}", path.display()))?;
        list_zip_entries_from_reader(file, &path.display().to_string(), password)
    }

    /// 从本地 ZIP 读取指定条目字节。
    fn read_entry_bytes(
        &self,
        path: &Path,
        entry_path: &str,
        password: Option<&str>,
    ) -> Result<Vec<u8>> {
        read_zip_entry_bytes(path, entry_path, password)
    }

    /// 从本地 ZIP 流式读取指定条目内容。
    fn stream_entry(
        &self,
        path: &Path,
        entry_path: &str,
        password: Option<&str>,
        consumer: &mut ArchiveEntryConsumer<'_>,
    ) -> Result<()> {
        let file =
            File::open(path).with_context(|| format!("无法打开 ZIP 压缩包：{}", path.display()))?;
        stream_zip_entry_from_reader(
            file,
            entry_path,
            &path.display().to_string(),
            password,
            consumer,
        )
    }

    /// ZIP 支持会话式读取：一次打开复用句柄，避免大包逐条目重解析中央目录。
    fn open_session(
        &self,
        path: &Path,
        password: Option<&str>,
    ) -> Result<Option<Box<dyn ArchiveEntrySession>>> {
        let file =
            File::open(path).with_context(|| format!("无法打开 ZIP 压缩包：{}", path.display()))?;
        let session = ZipEntrySession::new(file, path.display().to_string(), password)?;
        Ok(Some(Box::new(session)))
    }
}

/// ZIP 会话：持有一次打开的压缩包句柄，跨条目复用已解析的中央目录。
pub(crate) struct ZipEntrySession<R>
where
    R: Read + Seek,
{
    /// 已解析的 ZIP 句柄。
    archive: ZipArchive<R>,
    /// 错误提示使用的来源名称。
    source_label: String,
    /// 解密密码；整个会话共用。
    password: Option<String>,
    /// 规范化条目名到中央目录序号的索引缓存；首个按名查找未命中时构建。
    normalized_index: Option<NormalizedEntryIndex>,
}

impl<R> ZipEntrySession<R>
where
    R: Read + Seek,
{
    /// 打开句柄并解析中央目录；后续条目读取不再重复解析。
    fn new(reader: R, source_label: String, password: Option<&str>) -> Result<Self> {
        let archive = ZipArchive::new(reader)
            .with_context(|| format!("无法解析 ZIP 压缩包：{source_label}"))?;
        Ok(Self {
            archive,
            source_label,
            password: password.map(str::to_string),
            normalized_index: None,
        })
    }
}

impl<R> ArchiveEntrySession for ZipEntrySession<R>
where
    R: Read + Seek + Send,
{
    fn list_entries(&mut self) -> Result<Vec<ArchiveEntryInfo>> {
        list_zip_entries_in_archive(
            &mut self.archive,
            &self.source_label,
            self.password.as_deref(),
        )
    }

    fn stream_entry(
        &mut self,
        entry_path: &str,
        consumer: &mut ArchiveEntryConsumer<'_>,
    ) -> Result<()> {
        stream_zip_entry_in_archive(
            &mut self.archive,
            entry_path,
            &self.source_label,
            self.password.as_deref(),
            &mut self.normalized_index,
            consumer,
        )
    }
}

/// 从任意可读可 seek 的输入枚举 ZIP 条目。
///
/// 参数说明：
/// - `reader`：ZIP 数据来源，可为本地文件或内存 Cursor。
/// - `source_label`：错误提示中的来源名称。
///
/// 返回值：压缩包内条目列表；不读取日志正文。
///
/// 说明：同一 ZIP 内加密条目通常共用密码，密码校验只需在首个加密条目上执行一次，
/// 后续条目直接信任已验证的密码，避免 AES 密钥派生在大压缩包上重复执行。
pub(crate) fn list_zip_entries_from_reader<R>(
    reader: R,
    source_label: &str,
    password: Option<&str>,
) -> Result<Vec<ArchiveEntryInfo>>
where
    R: Read + Seek,
{
    let mut archive =
        ZipArchive::new(reader).with_context(|| format!("无法解析 ZIP 压缩包：{source_label}"))?;
    list_zip_entries_in_archive(&mut archive, source_label, password)
}

/// 在已解析的 ZIP 句柄上枚举条目；会话与单次枚举共用同一实现。
fn list_zip_entries_in_archive<R>(
    archive: &mut ZipArchive<R>,
    source_label: &str,
    password: Option<&str>,
) -> Result<Vec<ArchiveEntryInfo>>
where
    R: Read + Seek,
{
    let mut entries = Vec::new();
    let mut password_verified = false;

    for index in 0..archive.len() {
        let metadata = read_zip_entry_metadata(archive, index, source_label)?;
        if metadata.encrypted && !password_verified {
            ensure_zip_entry_password(archive, index, metadata.encrypted, password, source_label)?;
            password_verified = true;
        }
        if metadata.path.is_empty() {
            continue;
        }

        entries.push(ArchiveEntryInfo {
            path: metadata.path,
            is_dir: metadata.is_dir,
            unpacked_size: (!metadata.is_dir).then_some(metadata.unpacked_size),
        });
    }

    Ok(entries)
}

/// 从本地 ZIP 压缩包读取指定条目的完整字节。
///
/// 返回值：条目内容字节；用于内嵌 ZIP 的内存枚举，不落盘解压。
pub(crate) fn read_zip_entry_bytes(
    path: &Path,
    entry_path: &str,
    password: Option<&str>,
) -> Result<Vec<u8>> {
    let file =
        File::open(path).with_context(|| format!("无法打开 ZIP 压缩包：{}", path.display()))?;
    read_zip_entry_bytes_from_reader(file, entry_path, &path.display().to_string(), password)
}

/// 从任意 ZIP 数据源读取指定条目的完整字节。
///
/// 参数说明：
/// - `reader`：ZIP 数据来源，可为本地文件或内存 Cursor。
/// - `entry_path`：需要读取的内部条目路径。
/// - `source_label`：错误提示中的来源名称。
pub(crate) fn read_zip_entry_bytes_from_reader<R>(
    reader: R,
    entry_path: &str,
    source_label: &str,
    password: Option<&str>,
) -> Result<Vec<u8>>
where
    R: Read + Seek,
{
    let mut bytes = Vec::new();
    stream_zip_entry_from_reader(reader, entry_path, source_label, password, &mut |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(bytes)
}

/// 从任意 ZIP 数据源流式读取指定条目。
///
/// 参数说明：
/// - `reader`：ZIP 数据来源，可为本地文件或内存 Cursor。
/// - `entry_path`：需要读取的内部条目路径。
/// - `source_label`：错误提示中的来源名称。
/// - `consumer`：接收解压后字节分片的回调。
pub(crate) fn stream_zip_entry_from_reader<R>(
    reader: R,
    entry_path: &str,
    source_label: &str,
    password: Option<&str>,
    consumer: &mut ArchiveEntryConsumer<'_>,
) -> Result<()>
where
    R: Read + Seek,
{
    let mut archive =
        ZipArchive::new(reader).with_context(|| format!("无法解析 ZIP 压缩包：{source_label}"))?;
    let mut normalized_index = None;
    stream_zip_entry_in_archive(
        &mut archive,
        entry_path,
        source_label,
        password,
        &mut normalized_index,
        consumer,
    )
}

/// 规范化条目名到中央目录序号的索引：按名直接查找未命中时一次构建，之后查找为 O(1)。
///
/// 说明：Windows 打包的 ZIP 条目名使用反斜杠，调用方传入的是归一化后的正斜杠路径，
/// 直接按名查找必然全部未命中；若每个条目都线性扫描兜底，数万条目的包会退化为 O(n²)，
/// 实测 1.7 万条目耗时约两分钟，索引缓存后同包解压降至秒级。
type NormalizedEntryIndex = std::collections::HashMap<String, usize>;

/// 构建规范化条目名索引；同名冲突保留首个条目，与线性扫描的命中顺序一致。
fn build_normalized_entry_index<R>(
    archive: &mut ZipArchive<R>,
    source_label: &str,
) -> Result<NormalizedEntryIndex>
where
    R: Read + Seek,
{
    let mut index = NormalizedEntryIndex::with_capacity(archive.len());
    for entry_index in 0..archive.len() {
        let entry_path = read_zip_entry_metadata(archive, entry_index, source_label)?.path;
        index.entry(entry_path).or_insert(entry_index);
    }
    Ok(index)
}

/// 在已解析的 ZIP 句柄上流式输出条目；会话与单次读取共用同一实现。
fn stream_zip_entry_in_archive<R>(
    archive: &mut ZipArchive<R>,
    entry_path: &str,
    source_label: &str,
    password: Option<&str>,
    normalized_index: &mut Option<NormalizedEntryIndex>,
    consumer: &mut ArchiveEntryConsumer<'_>,
) -> Result<()>
where
    R: Read + Seek,
{
    let normalized_entry_path = normalize_archive_entry_path(entry_path);
    let mut buffer = [0_u8; 64 * 1024];

    // ZIP 中央目录支持按名称直接定位条目；大量 Runtime 日志逐个读取时可避免每次线性扫描全部条目。
    match open_zip_entry_by_name(archive, &normalized_entry_path, password, source_label) {
        Ok(mut file) => {
            if file.is_dir() {
                bail!("ZIP 条目是目录，无法读取内容：{normalized_entry_path}");
            }
            stream_open_zip_file(
                &mut file,
                &normalized_entry_path,
                source_label,
                &mut buffer,
                consumer,
            )?;
            return Ok(());
        }
        Err(error) if is_zip_file_not_found(&error) => {}
        Err(error) => return Err(error),
    }

    // 部分异常压缩包使用反斜杠或不规范路径名：按名未命中时构建规范化名称索引定位。
    if normalized_index.is_none() {
        *normalized_index = Some(build_normalized_entry_index(archive, source_label)?);
    }
    let Some(&entry_index) = normalized_index
        .as_ref()
        .and_then(|index| index.get(&normalized_entry_path))
    else {
        anyhow::bail!("无法读取 ZIP 条目 {normalized_entry_path}：{source_label}");
    };
    let metadata = read_zip_entry_metadata(archive, entry_index, source_label)?;
    let (is_dir, encrypted) = (metadata.is_dir, metadata.encrypted);
    if is_dir {
        bail!("ZIP 条目是目录，无法读取内容：{normalized_entry_path}");
    }

    let mut file =
        open_zip_entry_by_index(archive, entry_index, encrypted, password, source_label)?;
    stream_open_zip_file(
        &mut file,
        &normalized_entry_path,
        source_label,
        &mut buffer,
        consumer,
    )?;
    Ok(())
}

/// 读取 ZIP 条目的元数据；使用 raw 读取避免没有密码时直接触发解密错误。
fn read_zip_entry_metadata<R>(
    archive: &mut ZipArchive<R>,
    index: usize,
    source_label: &str,
) -> Result<ZipEntryMetadata>
where
    R: Read + Seek,
{
    let file = archive
        .by_index_raw(index)
        .map_err(|error| map_zip_error(error, source_label))
        .with_context(|| format!("无法读取 ZIP 第 {index} 个条目：{source_label}"))?;
    Ok(ZipEntryMetadata {
        path: zip_entry_path(file.name(), file.name_raw()),
        is_dir: file.is_dir(),
        encrypted: file.encrypted(),
        unpacked_size: file.size(),
    })
}

/// 统一快照与完整解压的条目路径；非法名称按有损解码展示，避免单个名称阻止整包枚举。
pub(super) fn zip_entry_path<'a>(name: Result<Cow<'a, str>, ZipError>, raw: &'a [u8]) -> String {
    normalize_archive_entry_path(&name.unwrap_or_else(|_| String::from_utf8_lossy(raw)))
}

/// ZIP 条目在不解密正文时即可获得的元数据。
struct ZipEntryMetadata {
    /// 规范化条目路径。
    path: String,
    /// 是否为目录。
    is_dir: bool,
    /// 是否加密。
    encrypted: bool,
    /// 解压后大小（字节）。
    unpacked_size: u64,
}

/// 确认加密 ZIP 条目已有密码并可通过底层库的解密头校验。
fn ensure_zip_entry_password<R>(
    archive: &mut ZipArchive<R>,
    index: usize,
    encrypted: bool,
    password: Option<&str>,
    source_label: &str,
) -> Result<()>
where
    R: Read + Seek,
{
    if !encrypted {
        return Ok(());
    }
    let Some(password) = password else {
        return Err(ArchivePasswordError::required(source_label).into());
    };
    archive
        .by_index_decrypt(index, password.as_bytes())
        .map(|_| ())
        .map_err(|error| map_zip_error(error, source_label))
}

/// 按名称打开 ZIP 条目，并根据是否传入密码自动走解密入口。
fn open_zip_entry_by_name<'a, R>(
    archive: &'a mut ZipArchive<R>,
    entry_path: &str,
    password: Option<&str>,
    source_label: &str,
) -> Result<zip::read::ZipFile<'a, R>>
where
    R: Read + Seek,
{
    match password {
        Some(password) => archive.by_name_decrypt(entry_path, password.as_bytes()),
        None => archive.by_name(entry_path),
    }
    .map_err(|error| map_zip_error(error, source_label))
}

/// 按序号打开 ZIP 条目，并根据条目加密标记选择解密入口。
fn open_zip_entry_by_index<'a, R>(
    archive: &'a mut ZipArchive<R>,
    index: usize,
    encrypted: bool,
    password: Option<&str>,
    source_label: &str,
) -> Result<zip::read::ZipFile<'a, R>>
where
    R: Read + Seek,
{
    if encrypted {
        let Some(password) = password else {
            return Err(ArchivePasswordError::required(source_label).into());
        };
        return archive
            .by_index_decrypt(index, password.as_bytes())
            .map_err(|error| map_zip_error(error, source_label));
    }

    archive
        .by_index(index)
        .map_err(|error| map_zip_error(error, source_label))
}

/// 将已经打开的 ZIP 条目流式输出给调用方。
pub(super) fn stream_open_zip_file<R>(
    file: &mut zip::read::ZipFile<'_, R>,
    normalized_entry_path: &str,
    source_label: &str,
    buffer: &mut [u8],
    consumer: &mut ArchiveEntryConsumer<'_>,
) -> Result<()>
where
    R: Read,
{
    // 不能在达到声明长度时提前返回：zip 在最后一次非空缓冲区读到 EOF 时校验 CRC。
    let mut remaining = file.size();
    loop {
        let read_count = file.read(buffer).with_context(|| {
            format!("无法读取 ZIP 条目内容 {normalized_entry_path}：{source_label}")
        })?;
        if read_count == 0 {
            if remaining != 0 {
                bail!("ZIP 条目短于声明长度：{normalized_entry_path}：{source_label}");
            }
            return Ok(());
        }
        remaining = remaining.checked_sub(read_count as u64).with_context(|| {
            format!("ZIP 条目超过声明长度：{normalized_entry_path}：{source_label}")
        })?;
        consumer(&buffer[..read_count])?;
    }
}

/// 返回 ZIP 错误是否只表示当前名称未命中。
fn is_zip_file_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ZipError>(),
            Some(ZipError::FileNotFound)
        )
    })
}

/// 将 zip crate 的密码错误转换为 Argus 统一错误。
fn map_zip_error(error: ZipError, source_label: &str) -> anyhow::Error {
    match error {
        ZipError::UnsupportedArchive(message) if message == ZipError::PASSWORD_REQUIRED => {
            ArchivePasswordError::required(source_label).into()
        }
        ZipError::InvalidPassword => ArchivePasswordError::invalid(source_label).into(),
        ZipError::UnsupportedArchive(message)
            if message.to_ascii_lowercase().contains("encrypted") =>
        {
            ArchivePasswordError::unsupported(source_label, message).into()
        }
        other => other.into(),
    }
}
