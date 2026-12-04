use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, OnceLock};

use crate::{
    AtomicBlockKind, BlockId, DocumentPosition, EditorSelection, InlineFont, ListDepthChange,
    SemanticBlock, SemanticBlockKind, SemanticDocument, SemanticInlineMark, SemanticMarkRange,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EngineMark {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) mark: SemanticInlineMark,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EngineFragmentBlock {
    pub(super) kind: SemanticBlockKind,
    pub(super) text: String,
    pub(super) marks: Vec<EngineMark>,
    pub(super) list_depth: usize,
}

#[derive(Debug, Clone)]
pub(super) struct SemanticBlockSnapshot(Arc<SharedBlock>);

#[derive(Debug, Clone)]
struct SharedBlock {
    data: SemanticBlockData,
    summary: OnceLock<BlockSummary>,
    semantic: OnceLock<SemanticBlock>,
}

#[derive(Debug, Clone, Copy)]
struct BlockSummary {
    scalars: usize,
    words: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SemanticBlockData {
    pub(super) id: BlockId,
    pub(super) kind: SemanticBlockKind,
    pub(super) attributes: BTreeMap<String, String>,
    pub(super) text: Arc<String>,
    pub(super) marks: Vec<EngineMark>,
    pub(super) list_depth: usize,
}

impl From<SemanticBlockData> for SemanticBlockSnapshot {
    fn from(data: SemanticBlockData) -> Self {
        Self(Arc::new(SharedBlock {
            data,
            summary: OnceLock::new(),
            semantic: OnceLock::new(),
        }))
    }
}

impl PartialEq for SemanticBlockSnapshot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.data == other.0.data
    }
}

impl Eq for SemanticBlockSnapshot {}

impl SemanticBlockSnapshot {
    pub(super) fn paragraph_format(&self) -> parchmint_editor_api::ParagraphFormat {
        use parchmint_editor_api::{ParagraphFormat, TextAlignment};
        ParagraphFormat {
            alignment: self.attributes.get("data-alignment").and_then(|value| {
                match value.as_str() {
                    "left" => Some(TextAlignment::Start),
                    "center" => Some(TextAlignment::Center),
                    "right" => Some(TextAlignment::End),
                    "justify" => Some(TextAlignment::Justify),
                    _ => None,
                }
            }),
            line_spacing_percent: self
                .attributes
                .get("data-line-spacing")
                .and_then(|v| v.parse().ok()),
        }
    }

    fn marks_mut(&mut self) -> &mut Vec<EngineMark> {
        let shared = Arc::make_mut(&mut self.0);
        shared.semantic.take();
        // Inline marks change neither the text buffer nor its cached counts.
        &mut shared.data.marks
    }

    fn summary(&self) -> BlockSummary {
        *self.0.summary.get_or_init(|| {
            if is_atomic(self.kind) {
                BlockSummary {
                    scalars: 1,
                    words: 0,
                }
            } else {
                BlockSummary {
                    scalars: self.text.chars().count(),
                    words: self.text.split_whitespace().count(),
                }
            }
        })
    }

    pub(super) const fn allocation_size(&self) -> usize {
        // Include space for the lazily retained semantic payload even before
        // projection initializes it. Text/mark payloads are charged by undo.
        std::mem::size_of::<SharedBlock>()
            + 8 * std::mem::size_of::<usize>()
            + 2 * std::mem::size_of::<String>()
            + std::mem::size_of::<Vec<SemanticMarkRange>>()
    }

    fn semantic_projection(&self) -> SemanticBlock {
        self.0
            .semantic
            .get_or_init(|| {
                let marks = self
                    .marks
                    .iter()
                    .map(|mark| {
                        SemanticMarkRange::new(
                            EditorSelection::new(
                                DocumentPosition::from(mark.start as u64),
                                DocumentPosition::from(mark.end as u64),
                            ),
                            mark.mark.clone(),
                        )
                    })
                    .collect();
                SemanticBlock::from_shared_text(
                    self.id,
                    self.kind,
                    self.attributes.get("data-style-id").cloned(),
                    self.text.clone(),
                    marks,
                )
                .with_list_depth(self.list_depth)
                .with_paragraph_format(self.paragraph_format())
            })
            .clone()
    }
}

impl Deref for SemanticBlockSnapshot {
    type Target = SemanticBlockData;

    fn deref(&self) -> &Self::Target {
        &self.0.data
    }
}

impl DerefMut for SemanticBlockSnapshot {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // Undo, queued saves, and retained revisions share unchanged paragraphs.
        // Text has its own copy-on-write buffer, so mark/style edits share it.
        let shared = Arc::make_mut(&mut self.0);
        shared.summary.take();
        shared.semantic.take();
        &mut shared.data
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SemanticDocumentSnapshot {
    pub(super) blocks: Vec<SemanticBlockSnapshot>,
    pub(super) canonical_html: bool,
}

impl SemanticDocumentSnapshot {
    pub(super) fn plain_text(&self) -> String {
        self.blocks
            .iter()
            .map(|block| match block.kind {
                SemanticBlockKind::SceneBreak | SemanticBlockKind::PageBreak => "\u{fffc}",
                _ => block.text.as_str(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn word_count(&self) -> usize {
        self.blocks.iter().map(|block| block.summary().words).sum()
    }

    fn scalar_len(&self) -> usize {
        self.blocks
            .iter()
            .map(|block| block.summary().scalars)
            .sum::<usize>()
            + self.blocks.len().saturating_sub(1)
    }

    pub(super) fn semantic_projection(&self) -> SemanticDocument {
        let blocks = self
            .blocks
            .iter()
            .map(SemanticBlockSnapshot::semantic_projection)
            .collect();
        SemanticDocument::new(blocks)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EngineEdit {
    pub(super) at: usize,
    removed: usize,
    inserted: String,
}

impl EngineEdit {
    pub(super) fn new(at: usize, removed: usize, inserted: String) -> Self {
        Self {
            at,
            removed,
            inserted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PositionMapping {
    at: usize,
    removed: usize,
    inserted: usize,
}

impl PositionMapping {
    pub(super) const fn identity() -> Self {
        Self {
            at: 0,
            removed: 0,
            inserted: 0,
        }
    }

    pub(super) const fn inverse(self) -> Self {
        Self {
            at: self.at,
            removed: self.inserted,
            inserted: self.removed,
        }
    }

    pub(super) fn inserted_end(self) -> Result<usize, EngineError> {
        self.at
            .checked_add(self.inserted)
            .ok_or(EngineError::InvalidEdit)
    }

    pub(super) fn map(self, position: usize) -> Result<usize, EngineError> {
        let removed_end = self
            .at
            .checked_add(self.removed)
            .ok_or(EngineError::InvalidEdit)?;
        if position <= self.at {
            Ok(position)
        } else if position <= removed_end {
            self.at
                .checked_add(self.inserted)
                .ok_or(EngineError::InvalidEdit)
        } else {
            position
                .checked_sub(self.removed)
                .and_then(|value| value.checked_add(self.inserted))
                .ok_or(EngineError::InvalidEdit)
        }
    }

    /// Maps the identity of an unchanged nonempty text range. Boundary
    /// insertions stay outside it; changes through its interior invalidate it.
    pub(super) fn map_unchanged_range(
        self,
        start: usize,
        end: usize,
    ) -> Result<(usize, usize), EngineError> {
        if start >= end
            || self.overlaps((start, end - start))
            || (self.inserted > 0 && self.at > start && self.at < end)
        {
            return Err(EngineError::InvalidEdit);
        }
        let mapped_start = if self.removed == 0 && self.at == start {
            start
                .checked_add(self.inserted)
                .ok_or(EngineError::InvalidEdit)?
        } else {
            self.map(start)?
        };
        Ok((mapped_start, self.map(end)?))
    }

    pub(super) fn overlaps(self, range: (usize, usize)) -> bool {
        if self.removed == 0 {
            return false;
        }
        let (start, length) = range;
        let end = start.saturating_add(length);
        let removed_end = self.at.saturating_add(self.removed);
        if length == 0 {
            self.at < start && start < removed_end
        } else {
            start < removed_end && self.at < end
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EngineChange {
    mapping: PositionMapping,
    changed_blocks: Vec<BlockId>,
}

impl EngineChange {
    pub(super) const fn mapping(&self) -> PositionMapping {
        self.mapping
    }
    pub(super) fn changed_blocks(&self) -> &[BlockId] {
        &self.changed_blocks
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EngineError {
    InvalidEdit,
    InvalidSnapshot,
}

pub(super) trait DocumentEngine {
    fn load(&mut self, document: SemanticDocumentSnapshot) -> Result<(), EngineError>;
    fn apply(&mut self, edit: EngineEdit) -> Result<EngineChange, EngineError>;
    fn replace_with_marks(
        &mut self,
        edit: EngineEdit,
        marks: Vec<EngineMark>,
    ) -> Result<EngineChange, EngineError>;
    fn replace_with_fragment(
        &mut self,
        start: usize,
        end: usize,
        blocks: Vec<EngineFragmentBlock>,
        fresh_ids: Vec<BlockId>,
    ) -> Result<EngineChange, EngineError>;
    fn toggle_inline_mark(
        &mut self,
        start: usize,
        end: usize,
        mark: SemanticInlineMark,
    ) -> Result<EngineChange, EngineError>;
    fn set_inline_font(
        &mut self,
        start: usize,
        end: usize,
        font: InlineFont,
    ) -> Result<Option<EngineChange>, EngineError>;
    fn set_link(
        &mut self,
        start: usize,
        end: usize,
        target: Option<String>,
    ) -> Result<EngineChange, EngineError>;
    fn toggle_block_format(
        &mut self,
        start: usize,
        end: usize,
        target: SemanticBlockKind,
    ) -> Result<EngineChange, EngineError>;
    fn insert_atomic_block(
        &mut self,
        at: usize,
        kind: AtomicBlockKind,
        atomic_id: BlockId,
        after_id: BlockId,
    ) -> Result<EngineChange, EngineError>;
    fn split_block(
        &mut self,
        start: usize,
        end: usize,
        after_id: BlockId,
    ) -> Result<EngineChange, EngineError>;
    fn adjust_list_depth(
        &mut self,
        start: usize,
        end: usize,
        change: ListDepthChange,
    ) -> Result<Option<EngineChange>, EngineError>;
    fn apply_paragraph_style(
        &mut self,
        start: usize,
        end: usize,
        style: String,
    ) -> Result<EngineChange, EngineError>;
    fn set_paragraph_format(
        &mut self,
        start: usize,
        end: usize,
        format: parchmint_editor_api::ParagraphFormatCommand,
    ) -> Result<EngineChange, EngineError>;
    fn snapshot(&self) -> SemanticDocumentSnapshot;
    fn inline_marks(&self, selection: EditorSelection) -> Vec<SemanticInlineMark>;
    fn selection_text(&self, start: usize, length: usize) -> String;
    fn scalar_len(&self) -> usize;
}

#[derive(Debug, Default)]
pub(super) struct PrivateTextEngine {
    document: Option<SemanticDocumentSnapshot>,
}

impl DocumentEngine for PrivateTextEngine {
    fn inline_marks(&self, selection: EditorSelection) -> Vec<SemanticInlineMark> {
        let Some(document) = &self.document else {
            return Vec::new();
        };
        let start = selection.start().value() as usize;
        let end = selection.end().value() as usize;
        let mut offset = 0;
        let mut common: Option<Vec<SemanticInlineMark>> = None;
        for block in &document.blocks {
            let len = block_scalar_len(block);
            if selection.is_collapsed() && start >= offset && start <= offset + len {
                let local = start - offset;
                return block
                    .marks
                    .iter()
                    .filter(|mark| {
                        if local == 0 {
                            mark.start == 0 && mark.end > 0
                        } else {
                            mark.start < local && mark.end >= local
                        }
                    })
                    .map(|mark| mark.mark.clone())
                    .collect();
            }
            let local_start = start.saturating_sub(offset).min(len);
            let local_end = end.saturating_sub(offset).min(len);
            if local_start < local_end {
                let marks = block
                    .marks
                    .iter()
                    .filter(|mark| {
                        range_fully_marked(&block.marks, local_start, local_end, &mark.mark)
                    })
                    .map(|mark| mark.mark.clone())
                    .collect::<Vec<_>>();
                match &mut common {
                    Some(common) => common.retain(|mark| marks.contains(mark)),
                    None => common = Some(marks),
                }
            }
            offset += len + 1;
        }
        common.unwrap_or_default()
    }

    fn load(&mut self, document: SemanticDocumentSnapshot) -> Result<(), EngineError> {
        if document.blocks.is_empty() {
            return Err(EngineError::InvalidSnapshot);
        }
        self.document = Some(document);
        Ok(())
    }

    fn apply(&mut self, edit: EngineEdit) -> Result<EngineChange, EngineError> {
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let (block_index, local_start) = locate_position(&document.blocks, edit.at, true)?;
        let removed_end = local_start
            .checked_add(edit.removed)
            .ok_or(EngineError::InvalidEdit)?;
        // Positions at a paragraph's end belong to that paragraph; the next
        // paragraph starts one scalar later, after the paragraph separator.
        let (end_offset, local_end) =
            locate_position(&document.blocks[block_index..], removed_end, true)?;
        let end_block = block_index + end_offset;
        if document.blocks[block_index..=end_block]
            .iter()
            .any(|block| is_atomic(block.kind))
        {
            return Err(EngineError::InvalidEdit);
        }
        let inserted_len = edit.inserted.chars().count();
        let changed_block = document.blocks[block_index].id;
        if block_index == end_block {
            let block = &mut document.blocks[block_index];
            let (byte_start, byte_end) = if block.summary().scalars == block.text.len() {
                (local_start, local_end)
            } else {
                scalar_range_to_bytes(&block.text, local_start, local_end)
                    .ok_or(EngineError::InvalidEdit)?
            };
            let text = &mut block.text;
            if let Some(unique) = Arc::get_mut(text) {
                unique.replace_range(byte_start..byte_end, &edit.inserted);
            } else {
                // Undo retains the original. Build the final buffer once, without
                // cloning the old paragraph and then growing that copy on insert.
                let mut updated = String::with_capacity(
                    text.len() - (byte_end - byte_start) + edit.inserted.len(),
                );
                updated.push_str(&text[..byte_start]);
                updated.push_str(&edit.inserted);
                updated.push_str(&text[byte_end..]);
                *text = Arc::new(updated);
            }
            update_marks_for_edit(block.marks_mut(), local_start, local_end, inserted_len);
        } else {
            let first = &document.blocks[block_index];
            let last = &document.blocks[end_block];
            let start_byte =
                scalar_to_byte(&first.text, local_start).ok_or(EngineError::InvalidEdit)?;
            let end_byte = scalar_to_byte(&last.text, local_end).ok_or(EngineError::InvalidEdit)?;
            let text = format!(
                "{}{}{}",
                &first.text[..start_byte],
                edit.inserted,
                &last.text[end_byte..]
            );
            let mut marks = clipped_marks(&first.marks, 0, local_start);
            for mut mark in clipped_marks(&last.marks, local_end, last.text.chars().count()) {
                mark.start += local_start + inserted_len;
                mark.end += local_start + inserted_len;
                marks.push(mark);
            }
            let first = &mut document.blocks[block_index];
            first.text = text.into();
            first.marks = marks;
            document.blocks.drain(block_index + 1..=end_block);
        }
        Ok(EngineChange {
            mapping: PositionMapping {
                at: edit.at,
                removed: edit.removed,
                inserted: inserted_len,
            },
            changed_blocks: vec![changed_block],
        })
    }

    fn replace_with_marks(
        &mut self,
        edit: EngineEdit,
        marks: Vec<EngineMark>,
    ) -> Result<EngineChange, EngineError> {
        let inserted_len = edit.inserted.chars().count();
        if marks
            .iter()
            .any(|mark| mark.start >= mark.end || mark.end > inserted_len)
        {
            return Err(EngineError::InvalidEdit);
        }
        let at = edit.at;
        let change = self.apply(edit)?;
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let (block_index, local_start) = locate_position(&document.blocks, at, true)?;
        let block = &mut document.blocks[block_index];
        let current = block.marks_mut();
        remove_marks_where(current, local_start, local_start + inserted_len, |_| true);
        if !marks.is_empty() {
            current.extend(marks.into_iter().map(|mark| EngineMark {
                start: local_start + mark.start,
                end: local_start + mark.end,
                mark: mark.mark,
            }));
            normalize_marks(current);
        }
        Ok(change)
    }

    fn replace_with_fragment(
        &mut self,
        start: usize,
        end: usize,
        blocks: Vec<EngineFragmentBlock>,
        fresh_ids: Vec<BlockId>,
    ) -> Result<EngineChange, EngineError> {
        if blocks.is_empty() || start > end {
            return Err(EngineError::InvalidEdit);
        }
        let document = self.document.as_ref().ok_or(EngineError::InvalidSnapshot)?;
        let before_len = document.scalar_len();
        let (start_index, local_start) = locate_position(&document.blocks, start, true)?;
        let (end_index, local_end) = locate_position(&document.blocks, end, true)?;
        if start_index > end_index
            || document.blocks[start_index..=end_index]
                .iter()
                .any(|block| is_atomic(block.kind))
        {
            return Err(EngineError::InvalidEdit);
        }
        let start_block = document.blocks[start_index].clone();
        let end_block = document.blocks[end_index].clone();
        let start_len = start_block.text.chars().count();
        let end_len = end_block.text.chars().count();
        if local_start > start_len || local_end > end_len {
            return Err(EngineError::InvalidEdit);
        }

        let mut replacement = Vec::new();
        let mut ids = fresh_ids.into_iter();
        let prefix = if local_start > 0 {
            let byte =
                scalar_to_byte(&start_block.text, local_start).ok_or(EngineError::InvalidEdit)?;
            let mut prefix = start_block.clone();
            prefix.text = prefix.text[..byte].to_owned().into();
            prefix.marks = clipped_marks(&prefix.marks, 0, local_start);
            replacement.push(prefix);
            true
        } else {
            false
        };

        for (index, fragment) in blocks.into_iter().enumerate() {
            let id = if !prefix && index == 0 {
                start_block.id
            } else {
                ids.next().ok_or(EngineError::InvalidEdit)?
            };
            replacement.push(
                SemanticBlockData {
                    id,
                    kind: fragment.kind,
                    attributes: BTreeMap::new(),
                    text: fragment.text.into(),
                    marks: fragment.marks,
                    list_depth: fragment.list_depth,
                }
                .into(),
            );
        }

        if local_end < end_len {
            let byte =
                scalar_to_byte(&end_block.text, local_end).ok_or(EngineError::InvalidEdit)?;
            let suffix_id = if end_index != start_index {
                end_block.id
            } else {
                ids.next().ok_or(EngineError::InvalidEdit)?
            };
            let mut suffix = end_block;
            suffix.id = suffix_id;
            suffix.text = suffix.text[byte..].to_owned().into();
            suffix.marks = clipped_marks(&suffix.marks, local_end, end_len);
            replacement.push(suffix);
        }

        let changed_blocks = replacement.iter().map(|block| block.id).collect::<Vec<_>>();
        let mut after = document.clone();
        after.blocks.splice(start_index..=end_index, replacement);
        let after_len = after.scalar_len();
        let retained = before_len
            .checked_sub(end - start)
            .ok_or(EngineError::InvalidEdit)?;
        let inserted = after_len
            .checked_sub(retained)
            .ok_or(EngineError::InvalidEdit)?;
        self.document = Some(after);
        Ok(EngineChange {
            mapping: PositionMapping {
                at: start,
                removed: end - start,
                inserted,
            },
            changed_blocks,
        })
    }

    fn toggle_inline_mark(
        &mut self,
        start: usize,
        end: usize,
        mark: SemanticInlineMark,
    ) -> Result<EngineChange, EngineError> {
        if start >= end {
            return Err(EngineError::InvalidEdit);
        }
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let mut changed = Vec::new();
        let mut offset = 0usize;
        let fully_marked = document.blocks.iter().all(|block| {
            let len = block_scalar_len(block);
            let local_start = start.saturating_sub(offset).min(len);
            let local_end = end.saturating_sub(offset).min(len);
            offset = offset.saturating_add(len).saturating_add(1);
            is_atomic(block.kind)
                || local_start >= local_end
                || range_fully_marked(&block.marks, local_start, local_end, &mark)
        });
        offset = 0;
        for block in &mut document.blocks {
            let len = block_scalar_len(block);
            let local_start = start.saturating_sub(offset).min(len);
            let local_end = end.saturating_sub(offset).min(len);
            if !is_atomic(block.kind) && local_start < local_end {
                if fully_marked {
                    remove_mark(block.marks_mut(), local_start, local_end, &mark);
                } else {
                    add_mark(block.marks_mut(), local_start, local_end, mark.clone());
                }
                changed.push(block.id);
            }
            offset = offset.saturating_add(len).saturating_add(1);
        }
        if changed.is_empty() {
            return Err(EngineError::InvalidEdit);
        }
        Ok(EngineChange {
            mapping: PositionMapping::identity(),
            changed_blocks: changed,
        })
    }

    fn set_inline_font(
        &mut self,
        start: usize,
        end: usize,
        font: InlineFont,
    ) -> Result<Option<EngineChange>, EngineError> {
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let mut changed = Vec::new();
        let mut offset = 0usize;
        for block in &mut document.blocks {
            let len = block_scalar_len(block);
            let local_start = start.saturating_sub(offset).min(len);
            let local_end = end.saturating_sub(offset).min(len);
            if !is_atomic(block.kind) && local_start < local_end {
                let before = block.marks.clone();
                remove_marks_where(block.marks_mut(), local_start, local_end, |mark| {
                    font.matches(mark)
                });
                if let Some(mark) = font.mark() {
                    add_mark(block.marks_mut(), local_start, local_end, mark);
                }
                if block.marks != before {
                    changed.push(block.id);
                }
            }
            offset = offset.saturating_add(len).saturating_add(1);
        }
        Ok((!changed.is_empty()).then_some(EngineChange {
            mapping: PositionMapping::identity(),
            changed_blocks: changed,
        }))
    }

    fn set_link(
        &mut self,
        start: usize,
        end: usize,
        target: Option<String>,
    ) -> Result<EngineChange, EngineError> {
        if start >= end {
            return Err(EngineError::InvalidEdit);
        }
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let mut changed = Vec::new();
        let mut offset = 0usize;
        for block in &mut document.blocks {
            let len = block_scalar_len(block);
            let local_start = start.saturating_sub(offset).min(len);
            let local_end = end.saturating_sub(offset).min(len);
            if !is_atomic(block.kind) && local_start < local_end {
                let before = block.marks.clone();
                remove_links(block.marks_mut(), local_start, local_end);
                if let Some(target) = &target {
                    add_mark(
                        block.marks_mut(),
                        local_start,
                        local_end,
                        SemanticInlineMark::Link(target.clone()),
                    );
                }
                if block.marks != before {
                    changed.push(block.id);
                }
            }
            offset = offset.saturating_add(len).saturating_add(1);
        }
        if changed.is_empty() {
            return Err(EngineError::InvalidEdit);
        }
        Ok(EngineChange {
            mapping: PositionMapping::identity(),
            changed_blocks: changed,
        })
    }

    fn toggle_block_format(
        &mut self,
        start: usize,
        end: usize,
        target: SemanticBlockKind,
    ) -> Result<EngineChange, EngineError> {
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let mut selected = Vec::new();
        let mut offset = 0usize;
        for (index, block) in document.blocks.iter().enumerate() {
            let len = block_scalar_len(block);
            let block_end = offset.saturating_add(len);
            let intersects = if start == end {
                start >= offset && start <= block_end
            } else {
                start < block_end && offset < end
            };
            if intersects {
                if is_atomic(block.kind) {
                    return Err(EngineError::InvalidEdit);
                }
                selected.push(index);
            }
            offset = block_end.saturating_add(1);
        }
        if selected.is_empty() {
            return Err(EngineError::InvalidEdit);
        }
        let remove = selected
            .iter()
            .all(|index| document.blocks[*index].kind == target);
        let replacement = if remove {
            SemanticBlockKind::Paragraph
        } else {
            target
        };
        let mut changed = Vec::new();
        for index in selected {
            let block = &mut document.blocks[index];
            block.kind = replacement;
            if !matches!(
                replacement,
                SemanticBlockKind::UnorderedListItem | SemanticBlockKind::OrderedListItem
            ) {
                block.list_depth = 0;
            }
            changed.push(block.id);
        }
        Ok(EngineChange {
            mapping: PositionMapping::identity(),
            changed_blocks: changed,
        })
    }

    fn insert_atomic_block(
        &mut self,
        at: usize,
        kind: AtomicBlockKind,
        atomic_id: BlockId,
        after_id: BlockId,
    ) -> Result<EngineChange, EngineError> {
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let before_len = document.scalar_len();
        let (index, local) = locate_position(&document.blocks, at, true)?;
        let block = document.blocks[index].clone();
        let len = block_scalar_len(&block);
        if local > len {
            return Err(EngineError::InvalidEdit);
        }
        let atomic: SemanticBlockSnapshot = SemanticBlockData {
            id: atomic_id,
            kind: match kind {
                AtomicBlockKind::SceneBreak => SemanticBlockKind::SceneBreak,
                AtomicBlockKind::PageBreak => SemanticBlockKind::PageBreak,
            },
            attributes: BTreeMap::from([(
                "data-kind".into(),
                match kind {
                    AtomicBlockKind::SceneBreak => "scene-break".into(),
                    AtomicBlockKind::PageBreak => "page-break".into(),
                },
            )]),
            text: Arc::default(),
            marks: Vec::new(),
            list_depth: 0,
        }
        .into();
        let mut changed = vec![atomic_id];
        if is_atomic(block.kind) {
            let insertion = if local == 0 { index } else { index + 1 };
            document.blocks.insert(insertion, atomic);
        } else if local == 0 {
            document.blocks.insert(index, atomic);
        } else if local == len {
            document.blocks.insert(index + 1, atomic);
        } else {
            let byte = scalar_to_byte(&block.text, local).ok_or(EngineError::InvalidEdit)?;
            let mut before = block.clone();
            before.text = block.text[..byte].to_owned().into();
            before.marks = clipped_marks(&block.marks, 0, local);
            let mut after = block;
            after.id = after_id;
            after.text = after.text[byte..].to_owned().into();
            after.marks = clipped_marks(&after.marks, local, len);
            changed.extend([before.id, after.id]);
            document
                .blocks
                .splice(index..=index, [before, atomic, after]);
        }
        let after_len = document.scalar_len();
        let inserted = after_len
            .checked_sub(before_len)
            .ok_or(EngineError::InvalidEdit)?;
        Ok(EngineChange {
            mapping: PositionMapping {
                at,
                removed: 0,
                inserted,
            },
            changed_blocks: changed,
        })
    }

    fn split_block(
        &mut self,
        start: usize,
        end: usize,
        after_id: BlockId,
    ) -> Result<EngineChange, EngineError> {
        if start > end {
            return Err(EngineError::InvalidEdit);
        }
        if start != end {
            // Replace the selection and split the resulting paragraph as one
            // caller-owned transaction, including selections spanning blocks.
            self.apply(EngineEdit::new(start, end - start, String::new()))?;
            let mut change = self.split_block(start, start, after_id)?;
            change.mapping.removed = end - start;
            return Ok(change);
        }
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let (index, local_start) = locate_position(&document.blocks, start, true)?;
        let (end_index, local_end) = locate_position(&document.blocks, end, true)?;
        if index != end_index || is_atomic(document.blocks[index].kind) {
            return Err(EngineError::InvalidEdit);
        }

        let block = document.blocks[index].clone();
        let len = block.text.chars().count();
        if local_start > local_end || local_end > len {
            return Err(EngineError::InvalidEdit);
        }

        if local_start == 0
            && local_end == 0
            && block.text.is_empty()
            && matches!(
                block.kind,
                SemanticBlockKind::UnorderedListItem | SemanticBlockKind::OrderedListItem
            )
        {
            let current = &mut document.blocks[index];
            current.kind = SemanticBlockKind::Paragraph;
            current.list_depth = 0;
            current
                .attributes
                .insert("data-style-id".into(), "body".into());
            let changed = current.id;
            return Ok(EngineChange {
                mapping: PositionMapping::identity(),
                changed_blocks: vec![changed],
            });
        }

        let (start_byte, end_byte) = scalar_range_to_bytes(&block.text, local_start, local_end)
            .ok_or(EngineError::InvalidEdit)?;
        let mut before = block.clone();
        before.text = block.text[..start_byte].to_owned().into();
        before.marks = clipped_marks(&block.marks, 0, local_start);

        let mut after = block;
        after.id = after_id;
        after.text = after.text[end_byte..].to_owned().into();
        after.marks = clipped_marks(&after.marks, local_end, len);
        if matches!(
            after.kind,
            SemanticBlockKind::Heading1 | SemanticBlockKind::Heading2 | SemanticBlockKind::Heading3
        ) {
            after.kind = SemanticBlockKind::Paragraph;
            after.list_depth = 0;
            after
                .attributes
                .insert("data-style-id".into(), "body".into());
        }

        let before_id = before.id;
        document.blocks.splice(index..=index, [before, after]);
        Ok(EngineChange {
            mapping: PositionMapping {
                at: start,
                removed: end - start,
                inserted: 1,
            },
            changed_blocks: vec![before_id, after_id],
        })
    }

    fn adjust_list_depth(
        &mut self,
        start: usize,
        end: usize,
        change: ListDepthChange,
    ) -> Result<Option<EngineChange>, EngineError> {
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let mut selected = Vec::new();
        let mut offset = 0usize;
        for (index, block) in document.blocks.iter().enumerate() {
            let len = block_scalar_len(block);
            let block_end = offset.saturating_add(len);
            let intersects = if start == end {
                start >= offset && start <= block_end
            } else {
                start < block_end && offset < end
            };
            if intersects {
                if !matches!(
                    block.kind,
                    SemanticBlockKind::UnorderedListItem | SemanticBlockKind::OrderedListItem
                ) {
                    return Ok(None);
                }
                selected.push(index);
            }
            offset = block_end.saturating_add(1);
        }
        if selected.is_empty() {
            return Ok(None);
        }

        match change {
            ListDepthChange::Indent => {
                let first = selected[0];
                if first == 0 {
                    return Ok(None);
                }
                let current = &document.blocks[first];
                let previous = &document.blocks[first - 1];
                if previous.kind != current.kind || previous.list_depth != current.list_depth {
                    return Ok(None);
                }
                for index in &selected {
                    document.blocks[*index].list_depth = document.blocks[*index]
                        .list_depth
                        .checked_add(1)
                        .ok_or(EngineError::InvalidEdit)?;
                }
            }
            ListDepthChange::Outdent => {
                if selected
                    .iter()
                    .any(|index| document.blocks[*index].list_depth == 0)
                {
                    return Ok(None);
                }
                for index in &selected {
                    document.blocks[*index].list_depth -= 1;
                }
            }
        }
        let changed_blocks = selected
            .into_iter()
            .map(|index| document.blocks[index].id)
            .collect();
        Ok(Some(EngineChange {
            mapping: PositionMapping::identity(),
            changed_blocks,
        }))
    }

    fn apply_paragraph_style(
        &mut self,
        start: usize,
        end: usize,
        style: String,
    ) -> Result<EngineChange, EngineError> {
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let mut changed = Vec::new();
        let mut offset = 0usize;
        for block in &mut document.blocks {
            let len = block_scalar_len(block);
            let block_end = offset.saturating_add(len);
            let selected = if start == end {
                start >= offset && start <= block_end
            } else {
                start < block_end && offset < end
            };
            if selected {
                block
                    .attributes
                    .insert("data-style-id".into(), style.clone());
                changed.push(block.id);
            }
            offset = block_end.saturating_add(1);
        }
        if changed.is_empty() {
            return Err(EngineError::InvalidEdit);
        }
        Ok(EngineChange {
            mapping: PositionMapping::identity(),
            changed_blocks: changed,
        })
    }

    fn set_paragraph_format(
        &mut self,
        start: usize,
        end: usize,
        format: parchmint_editor_api::ParagraphFormatCommand,
    ) -> Result<EngineChange, EngineError> {
        use parchmint_editor_api::{ParagraphFormatCommand, TextAlignment};
        let (key, value) = match format {
            ParagraphFormatCommand::Alignment(alignment) => (
                "data-alignment",
                match alignment {
                    TextAlignment::Start => "left",
                    TextAlignment::Center => "center",
                    TextAlignment::End => "right",
                    TextAlignment::Justify => "justify",
                }
                .to_owned(),
            ),
            ParagraphFormatCommand::LineSpacing(percent) if (50..=400).contains(&percent) => {
                ("data-line-spacing", percent.to_string())
            }
            _ => return Err(EngineError::InvalidEdit),
        };
        let document = self.document.as_mut().ok_or(EngineError::InvalidSnapshot)?;
        let mut changed = Vec::new();
        let mut offset = 0;
        for block in &mut document.blocks {
            let block_end = offset + block_scalar_len(block);
            if !is_atomic(block.kind)
                && ((start == end && start >= offset && start <= block_end)
                    || (start < end && start <= block_end && offset < end))
            {
                block.attributes.insert(key.into(), value.clone());
                changed.push(block.id);
            }
            offset = block_end + 1;
        }
        if changed.is_empty() {
            return Err(EngineError::InvalidEdit);
        }
        Ok(EngineChange {
            mapping: PositionMapping::identity(),
            changed_blocks: changed,
        })
    }

    fn snapshot(&self) -> SemanticDocumentSnapshot {
        self.document.clone().expect("loaded engine")
    }
    fn scalar_len(&self) -> usize {
        self.document
            .as_ref()
            .map_or(0, SemanticDocumentSnapshot::scalar_len)
    }
    fn selection_text(&self, mut start: usize, mut length: usize) -> String {
        let mut selected = String::new();
        let Some(document) = &self.document else {
            return selected;
        };
        for (index, block) in document.blocks.iter().enumerate() {
            if length == 0 {
                break;
            }
            let separator = (index + 1 < document.blocks.len()).then_some('\n');
            let scalars = block.summary().scalars + usize::from(separator.is_some());
            if start >= scalars {
                start -= scalars;
                continue;
            }
            let take = length.min(scalars - start);
            let text = if is_atomic(block.kind) {
                "\u{fffc}"
            } else {
                &block.text
            };
            selected.extend(text.chars().chain(separator).skip(start).take(take));
            length -= take;
            start = 0;
        }
        selected
    }
}

fn locate_position(
    blocks: &[SemanticBlockSnapshot],
    position: usize,
    prefer_previous: bool,
) -> Result<(usize, usize), EngineError> {
    let mut offset = 0usize;
    for (index, block) in blocks.iter().enumerate() {
        let len = block_scalar_len(block);
        let end = offset.checked_add(len).ok_or(EngineError::InvalidEdit)?;
        // Empty blocks have no scalar range, but their zero position is still
        // a valid insertion point. Without this explicit boundary case, a
        // later block observes a position smaller than its offset and the
        // subtraction below underflows.
        if position == offset && len == 0 {
            return Ok((index, 0));
        }
        if position >= offset
            && (position < end || position == end && (prefer_previous || index + 1 == blocks.len()))
        {
            return Ok((index, position - offset));
        }
        if position >= offset && position == end + 1 && !prefer_previous && index + 1 < blocks.len()
        {
            return Ok((index + 1, 0));
        }
        offset = end.checked_add(1).ok_or(EngineError::InvalidEdit)?;
    }
    Err(EngineError::InvalidEdit)
}

fn block_scalar_len(block: &SemanticBlockSnapshot) -> usize {
    block.summary().scalars
}

fn is_atomic(kind: SemanticBlockKind) -> bool {
    matches!(
        kind,
        SemanticBlockKind::SceneBreak | SemanticBlockKind::PageBreak
    )
}

fn clipped_marks(marks: &[EngineMark], start: usize, end: usize) -> Vec<EngineMark> {
    marks
        .iter()
        .filter_map(|mark| {
            let clipped_start = mark.start.max(start);
            let clipped_end = mark.end.min(end);
            (clipped_start < clipped_end).then(|| EngineMark {
                start: clipped_start - start,
                end: clipped_end - start,
                mark: mark.mark.clone(),
            })
        })
        .collect()
}

fn update_marks_for_edit(marks: &mut Vec<EngineMark>, start: usize, end: usize, inserted: usize) {
    let removed = end - start;
    let inherited: Vec<_> = marks
        .iter()
        .filter(|mark| mark.start < start && start < mark.end)
        .map(|mark| mark.mark.clone())
        .collect();
    for mark in marks.iter_mut() {
        if mark.end <= start {
            continue;
        }
        if mark.start >= end {
            mark.start = mark.start - removed + inserted;
            mark.end = mark.end - removed + inserted;
        } else {
            mark.start = mark.start.min(start);
            mark.end = if mark.end <= end {
                start
            } else {
                mark.end - removed + inserted
            };
        }
    }
    marks.retain(|mark| mark.start < mark.end);
    for mark in inherited {
        add_mark(marks, start, start + inserted, mark);
    }
    normalize_marks(marks);
}

fn range_fully_marked(
    marks: &[EngineMark],
    start: usize,
    end: usize,
    kind: &SemanticInlineMark,
) -> bool {
    let mut covered = start;
    let mut spans: Vec<_> = marks
        .iter()
        .filter(|mark| &mark.mark == kind && mark.end > start && mark.start < end)
        .collect();
    spans.sort_by_key(|mark| mark.start);
    for mark in spans {
        if mark.start > covered {
            return false;
        }
        covered = covered.max(mark.end);
        if covered >= end {
            return true;
        }
    }
    false
}

fn add_mark(marks: &mut Vec<EngineMark>, start: usize, end: usize, mark: SemanticInlineMark) {
    if start < end {
        marks.push(EngineMark { start, end, mark });
        normalize_marks(marks);
    }
}

fn remove_mark(marks: &mut Vec<EngineMark>, start: usize, end: usize, kind: &SemanticInlineMark) {
    remove_marks_where(marks, start, end, |mark| mark == kind);
}

fn remove_links(marks: &mut Vec<EngineMark>, start: usize, end: usize) {
    remove_marks_where(marks, start, end, |mark| {
        matches!(mark, SemanticInlineMark::Link(_))
    });
}

fn remove_marks_where(
    marks: &mut Vec<EngineMark>,
    start: usize,
    end: usize,
    matches: impl Fn(&SemanticInlineMark) -> bool,
) {
    let mut replacements = Vec::new();
    marks.retain(|mark| {
        if !matches(&mark.mark) || mark.end <= start || mark.start >= end {
            return true;
        }
        if mark.start < start {
            replacements.push(EngineMark {
                start: mark.start,
                end: start,
                mark: mark.mark.clone(),
            });
        }
        if mark.end > end {
            replacements.push(EngineMark {
                start: end,
                end: mark.end,
                mark: mark.mark.clone(),
            });
        }
        false
    });
    marks.extend(replacements);
    normalize_marks(marks);
}

fn normalize_marks(marks: &mut Vec<EngineMark>) {
    marks.sort_by(|a, b| (&a.mark, a.start, a.end).cmp(&(&b.mark, b.start, b.end)));
    marks.dedup_by(|mark, previous| {
        if previous.mark == mark.mark && mark.start <= previous.end {
            previous.end = previous.end.max(mark.end);
            true
        } else {
            false
        }
    });
}

fn scalar_to_byte(text: &str, scalar: usize) -> Option<usize> {
    scalar_range_to_bytes(text, scalar, scalar).map(|(byte, _)| byte)
}

/// Resolves both endpoints in one UTF-8 scan. Most edits replace a range within
/// one paragraph, so scanning from the paragraph start twice needlessly repeats
/// work proportional to the caret's distance from the start.
fn scalar_range_to_bytes(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    if start > end {
        return None;
    }
    let mut byte_start = None;
    let mut byte_end = None;
    let mut scalar_count = 0;
    for (scalar, (byte, _)) in text.char_indices().enumerate() {
        scalar_count = scalar + 1;
        if scalar == start {
            byte_start = Some(byte);
        }
        if scalar == end {
            byte_end = Some(byte);
        }
        if byte_start.is_some() && byte_end.is_some() {
            break;
        }
    }
    if start == scalar_count {
        byte_start = Some(text.len());
    }
    if end == scalar_count {
        byte_end = Some(text.len());
    }
    Some((byte_start?, byte_end?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_range_byte_offsets_share_unicode_boundaries() {
        let text = "aλ📝z";
        assert_eq!(scalar_range_to_bytes(text, 0, 0), Some((0, 0)));
        assert_eq!(scalar_range_to_bytes(text, 1, 3), Some((1, 7)));
        assert_eq!(scalar_range_to_bytes(text, 3, 4), Some((7, 8)));
        assert_eq!(scalar_range_to_bytes(text, 4, 4), Some((8, 8)));
        assert_eq!(scalar_range_to_bytes(text, 3, 2), None);
        assert_eq!(scalar_range_to_bytes(text, 0, 5), None);
    }

    fn block(id: u8, kind: SemanticBlockKind, text: &str) -> SemanticBlockSnapshot {
        SemanticBlockData {
            id: BlockId::from_bytes([id; 16]),
            kind,
            attributes: BTreeMap::new(),
            text: text.to_owned().into(),
            marks: Vec::new(),
            list_depth: 0,
        }
        .into()
    }

    #[test]
    fn every_text_replacement_handles_paragraph_boundaries_and_empty_lines() {
        let original = SemanticDocumentSnapshot {
            blocks: vec![
                block(1, SemanticBlockKind::Paragraph, "é🦀"),
                block(2, SemanticBlockKind::Paragraph, ""),
                block(3, SemanticBlockKind::Paragraph, "last"),
                block(4, SemanticBlockKind::Paragraph, ""),
            ],
            canonical_html: true,
        };
        let text = original.plain_text();
        let chars = text.chars().collect::<Vec<_>>();
        for start in 0..=chars.len() {
            for end in start..=chars.len() {
                for inserted in ["", "\t", "尾", "two\nlines"] {
                    let mut engine = PrivateTextEngine::default();
                    engine.load(original.clone()).unwrap();
                    engine
                        .apply(EngineEdit::new(start, end - start, inserted.into()))
                        .unwrap_or_else(|error| {
                            panic!("{start}..{end} -> {inserted:?}: {error:?}")
                        });
                    let expected = chars[..start].iter().collect::<String>()
                        + inserted
                        + &chars[end..].iter().collect::<String>();
                    assert_eq!(engine.snapshot().plain_text(), expected);
                    assert_eq!(engine.scalar_len(), expected.chars().count());
                }
            }
        }
    }

    #[test]
    fn merging_paragraphs_preserves_surviving_marks_and_first_block_identity() {
        let mut first = block(1, SemanticBlockKind::Paragraph, "abc");
        first.marks = vec![EngineMark {
            start: 0,
            end: 3,
            mark: SemanticInlineMark::Bold,
        }];
        let mut last = block(2, SemanticBlockKind::Paragraph, "def");
        last.marks = vec![EngineMark {
            start: 0,
            end: 3,
            mark: SemanticInlineMark::Italic,
        }];
        let mut engine = PrivateTextEngine::default();
        engine
            .load(SemanticDocumentSnapshot {
                blocks: vec![first, last],
                canonical_html: true,
            })
            .unwrap();
        engine.apply(EngineEdit::new(2, 3, "".into())).unwrap();
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.plain_text(), "abef");
        assert_eq!(snapshot.blocks.len(), 1);
        assert_eq!(snapshot.blocks[0].id, BlockId::from_bytes([1; 16]));
        assert_eq!(
            snapshot.blocks[0].marks,
            vec![
                EngineMark {
                    start: 0,
                    end: 2,
                    mark: SemanticInlineMark::Bold
                },
                EngineMark {
                    start: 2,
                    end: 4,
                    mark: SemanticInlineMark::Italic
                },
            ]
        );
    }

    #[test]
    fn snapshots_share_unchanged_paragraphs_and_isolate_mutations() {
        let mut engine = PrivateTextEngine::default();
        engine
            .load(SemanticDocumentSnapshot {
                blocks: vec![
                    block(1, SemanticBlockKind::Paragraph, "éclair"),
                    block(2, SemanticBlockKind::Paragraph, "unchanged"),
                ],
                canonical_html: true,
            })
            .unwrap();
        let before = engine.snapshot();
        let before_semantic = before.semantic_projection();
        assert_eq!(
            before.blocks[0].text.as_ptr(),
            before_semantic.blocks()[0].text().as_ptr()
        );
        assert_eq!(before.word_count(), 2);
        assert_eq!(before.scalar_len(), 16);
        assert_eq!(
            before.blocks[0],
            block(1, SemanticBlockKind::Paragraph, "éclair")
        );
        engine.apply(EngineEdit::new(1, 0, "x".into())).unwrap();
        let edited = engine.snapshot();
        let edited_semantic = edited.semantic_projection();
        assert_eq!(before_semantic.blocks()[0].text(), "éclair");
        assert_eq!(edited_semantic.blocks()[0].text(), "éxclair");
        assert_eq!(
            before_semantic.blocks()[1].text().as_ptr(),
            edited_semantic.blocks()[1].text().as_ptr()
        );
        assert!(!Arc::ptr_eq(&before.blocks[0].0, &edited.blocks[0].0));
        assert!(Arc::ptr_eq(&before.blocks[1].0, &edited.blocks[1].0));
        assert_eq!(before.plain_text(), "éclair\nunchanged");
        assert_eq!(edited.plain_text(), "éxclair\nunchanged");
        assert_eq!(edited.scalar_len(), 17);
        engine
            .toggle_inline_mark(0, 1, SemanticInlineMark::Bold)
            .unwrap();
        let formatted = engine.snapshot();
        assert!(Arc::ptr_eq(
            &edited.blocks[0].text,
            &formatted.blocks[0].text
        ));
        assert!(formatted.blocks[0].0.summary.get().is_some());
        assert!(edited.blocks[0].marks.is_empty());
        assert_eq!(formatted.blocks[0].marks.len(), 1);
        assert_eq!(formatted.semantic_projection().blocks()[0].marks().len(), 1);
        assert!(edited_semantic.blocks()[0].marks().is_empty());
        assert!(Arc::ptr_eq(&before.blocks[1].0, &formatted.blocks[1].0));
        engine.load(before.clone()).unwrap();
        assert_eq!(
            engine.selection_text(0, engine.scalar_len()),
            before.plain_text()
        );
        assert_eq!(edited.plain_text(), "éxclair\nunchanged");
        engine.apply(EngineEdit::new(1, 0, " ".into())).unwrap();
        assert_eq!(engine.snapshot().word_count(), 3);
        assert_eq!(before.word_count(), 2);
        let mut atomic = before.blocks[0].clone();
        atomic.kind = SemanticBlockKind::SceneBreak;
        assert_eq!(
            atomic.semantic_projection().kind(),
            SemanticBlockKind::SceneBreak
        );
        assert_eq!(atomic.summary().scalars, 1);
        assert_eq!(atomic.summary().words, 0);
        assert_eq!(before.blocks[0].summary().scalars, 6);
        let mut restyled = before.blocks[0].clone();
        restyled
            .attributes
            .insert("data-style-id".into(), "heading-1".into());
        restyled.list_depth = 2;
        let restyled_semantic = restyled.semantic_projection();
        assert_eq!(restyled_semantic.paragraph_style(), Some("heading-1"));
        assert_eq!(restyled_semantic.list_depth(), 2);
        assert!(Arc::ptr_eq(&before.blocks[0].text, &restyled.text));
        assert_eq!(before_semantic.blocks()[0].paragraph_style(), None);
        assert_eq!(before_semantic.blocks()[0].list_depth(), 0);
    }

    #[test]
    fn every_selection_matches_flattened_text_across_unicode_and_atomic_blocks() {
        let mut engine = PrivateTextEngine::default();
        engine
            .load(SemanticDocumentSnapshot {
                blocks: vec![
                    block(1, SemanticBlockKind::Paragraph, ""),
                    block(
                        2,
                        SemanticBlockKind::Paragraph,
                        "é🦀 word\nnext\u{2003}tail",
                    ),
                    block(3, SemanticBlockKind::SceneBreak, ""),
                    block(4, SemanticBlockKind::Paragraph, ""),
                    block(5, SemanticBlockKind::PageBreak, ""),
                    block(6, SemanticBlockKind::Paragraph, "end\n"),
                    block(7, SemanticBlockKind::Paragraph, ""),
                ],
                canonical_html: true,
            })
            .unwrap();
        for inserted in ["", "尾\n ", "word"] {
            engine
                .apply(EngineEdit::new(2, 0, inserted.into()))
                .unwrap();
            let text = engine.snapshot().plain_text();
            assert_eq!(engine.scalar_len(), text.chars().count());
            for start in 0..=engine.scalar_len() {
                for end in start..=engine.scalar_len() {
                    assert_eq!(
                        engine.selection_text(start, end - start),
                        text.chars()
                            .skip(start)
                            .take(end - start)
                            .collect::<String>(),
                        "selection {start}..{end}"
                    );
                }
            }
        }
    }

    #[test]
    fn locate_position_accepts_an_empty_leading_block_without_underflowing() {
        let blocks = [
            block(1, SemanticBlockKind::Paragraph, ""),
            block(2, SemanticBlockKind::SceneBreak, ""),
        ];

        assert_eq!(locate_position(&blocks, 0, false), Ok((0, 0)));
    }
}
