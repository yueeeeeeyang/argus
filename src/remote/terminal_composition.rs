//! SSH 终端的输入法候选态；只保留尚未提交的文本，不把远端屏幕作为可编辑文档。

use std::ops::Range;

use uuid::Uuid;

use crate::infra::text_selection::{
    character_count, character_range_for_utf16_range, replace_character_range,
};

/// 每个连接独立的候选文本及选区；选区按 Unicode 字符计数。
pub(crate) struct TerminalComposition {
    /// 区分重连或失焦前的输入处理器，防止延迟提交进入新的输入上下文。
    pub generation: Uuid,
    pub text: String,
    pub selected_range: Range<usize>,
}

impl Default for TerminalComposition {
    fn default() -> Self {
        Self {
            generation: Uuid::new_v4(),
            text: String::new(),
            selected_range: 0..0,
        }
    }
}

impl TerminalComposition {
    /// 应用输入法的 UTF-16 替换与相对选区；不指定范围时替换整个候选文本。
    pub(crate) fn replace_marked(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        selected_range_utf16: Option<Range<usize>>,
    ) {
        let range = range_utf16
            .map(|range| character_range_for_utf16_range(&self.text, range))
            .unwrap_or(0..character_count(&self.text));
        let selection = selected_range_utf16
            .map(|range| character_range_for_utf16_range(text, range))
            .unwrap_or_else(|| character_count(text)..character_count(text));
        self.selected_range = range.start + selection.start..range.start + selection.end;
        self.text = replace_character_range(&self.text, range, text);
    }

    /// 提交或取消后清空候选态；同一次系统事件仍可继续提交下一段文本。
    pub(crate) fn clear(&mut self) {
        self.text.clear();
        self.selected_range = 0..0;
    }

    /// 离开输入上下文后使旧回调失效，避免重新聚焦时提交旧候选。
    pub(crate) fn invalidate(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marked_text_replacement_handles_utf16_and_partial_ranges() {
        let mut composition = TerminalComposition::default();
        composition.replace_marked(None, "中🙂文", Some(1..3));
        assert_eq!(composition.selected_range, 1..2);
        composition.replace_marked(Some(1..3), "国", Some(1..1));
        assert_eq!(composition.text, "中国文");
        assert_eq!(composition.selected_range, 2..2);
        composition.replace_marked(Some(99..99), "字", Some(99..99));
        assert_eq!(composition.text, "中国文字");
        assert_eq!(composition.selected_range, 4..4);
        composition.replace_marked(None, "", None);
        assert!(composition.text.is_empty());
        assert_eq!(composition.selected_range, 0..0);
    }
}
