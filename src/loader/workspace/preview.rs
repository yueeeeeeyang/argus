//! 只从正在写入的工作副本采集一次前缀，避免另启任务重复读取或解压。

use super::{
    CancellationToken, PREFIX_BYTES, PREVIEW_THRESHOLD_BYTES, Path, PathBuf, Result, bail,
    detect_archive_format, file_name_for,
};

pub(super) type PreviewCallback<'a> = Box<dyn FnOnce(PathBuf, Vec<u8>, u64) -> Result<()> + 'a>;
pub(super) type PrefixPreview<'a> = PrefixCollector<PreviewCallback<'a>>;

/// 批量加载和按需解压沿用各自的交付方式，统一只采集已成功写入的前缀。
pub(in crate::loader) struct PrefixCollector<C> {
    total: u64,
    bytes: Vec<u8>,
    callback: Option<C>,
}

impl<C> PrefixCollector<C> {
    /// 仅在大文件有预览接收方时分配内存，持续追加的本地日志仍读到实际末尾。
    pub(in crate::loader) fn new(callback: Option<C>, total: u64) -> Option<Self> {
        if total <= PREVIEW_THRESHOLD_BYTES || callback.is_none() {
            return None;
        }
        Some(Self {
            total,
            bytes: Vec::with_capacity(PREFIX_BYTES),
            callback,
        })
    }

    /// 按成功写入的字节数拼接，达到上限时一次性移交缓冲区及回调，后续块不再分配。
    pub(in crate::loader) fn take_prefix(&mut self, chunk: &[u8]) -> Option<(C, Vec<u8>)> {
        self.callback.as_ref()?;
        let remaining = PREFIX_BYTES - self.bytes.len();
        self.bytes
            .extend_from_slice(&chunk[..remaining.min(chunk.len())]);
        if self.bytes.len() < PREFIX_BYTES {
            return None;
        }
        Some((self.callback.take()?, std::mem::take(&mut self.bytes)))
    }
}

impl PrefixPreview<'_> {
    /// 按实际写入顺序拼接原始块。取消和交付错误直接中止加载，后续校验仍由完整读取负责。
    pub(super) fn record(
        &mut self,
        target: &Path,
        chunk: &[u8],
        cancellation: &CancellationToken,
    ) -> Result<()> {
        if let Some((callback, prefix)) = self.take_prefix(chunk) {
            if cancellation.is_cancelled() {
                bail!("已取消日志加载");
            }
            // 与来源树的文件头识别保持一致，防止改名后的嵌套归档被当作普通日志展示。
            if detect_archive_format(target).is_none() {
                callback(file_name_for(target).into(), prefix, self.total)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_writes_split_at_the_limit_and_transfer_the_prefix_once() {
        let size = PREVIEW_THRESHOLD_BYTES + 1;
        assert!(PrefixCollector::<()>::new(None, size).is_none());
        assert!(PrefixCollector::new(Some(()), PREVIEW_THRESHOLD_BYTES).is_none());
        let mut collector = PrefixCollector::new(Some(()), size).unwrap();
        assert!(collector.take_prefix(&[]).is_none());
        assert!(
            collector
                .take_prefix(&vec![b'a'; PREFIX_BYTES - 1])
                .is_none()
        );
        let ((), prefix) = collector.take_prefix(b"bc").unwrap();
        assert_eq!(prefix.len(), PREFIX_BYTES);
        assert!(prefix.ends_with(b"ab"));
        assert!(collector.take_prefix(&prefix).is_none());
        assert_eq!(collector.bytes.capacity(), 0);
    }
}
