use crate::draft::AttemptDraft;
use crate::model::{DirectiveOrigin, DirectivePos, FlatBlock, FlatRole};
use crate::protection::{FenceProtectionMode, transform_with_protection};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TextSlotKind {
    Directive {
        index: usize,
        origin: DirectiveOrigin,
        position: DirectivePos,
    },
    ItemText {
        index: usize,
        turn_index: u32,
        role: FlatRole,
        is_system_context: bool,
        is_leading: bool,
    },
    UnsignedThinking {
        index: usize,
        turn_index: u32,
    },
    ToolCallArgs {
        index: usize,
        turn_index: u32,
    },
    ToolResultOutput {
        index: usize,
        turn_index: u32,
        is_leading: bool,
    },
    ToolDescription {
        tool_index: usize,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextVisitorScope {
    pub visit_directives: bool,
    pub include_official_harness_directives: bool,
    pub visit_items: bool,
    pub visit_tool_call_args: bool,
    pub visit_tool_result_output: bool,
    pub visit_unsigned_thinking: bool,
    pub visit_tools: bool,
    pub only_system_context: bool,
    pub only_leading: bool,
    pub fence_protection: FenceProtectionMode,
}

impl Default for TextVisitorScope {
    fn default() -> Self {
        Self {
            visit_directives: true,
            include_official_harness_directives: false,
            visit_items: true,
            visit_tool_call_args: false,
            visit_tool_result_output: true,
            visit_unsigned_thinking: false,
            visit_tools: true,
            only_system_context: false,
            only_leading: false,
            fence_protection: FenceProtectionMode::FencedAndInline,
        }
    }
}

impl TextVisitorScope {
    pub fn all_mutable() -> Self {
        Self::default()
    }

    pub fn system_context_only() -> Self {
        Self {
            visit_directives: true,
            include_official_harness_directives: true,
            visit_items: true,
            visit_tool_call_args: false,
            visit_tool_result_output: false,
            visit_unsigned_thinking: false,
            visit_tools: false,
            only_system_context: true,
            only_leading: false,
            fence_protection: FenceProtectionMode::FencedAndInline,
        }
    }

    #[cfg(test)]
    pub fn leading_only() -> Self {
        Self {
            visit_directives: true,
            include_official_harness_directives: false,
            visit_items: true,
            visit_tool_call_args: false,
            visit_tool_result_output: false,
            visit_unsigned_thinking: false,
            visit_tools: false,
            only_system_context: false,
            only_leading: true,
            fence_protection: FenceProtectionMode::FencedAndInline,
        }
    }

    #[cfg(test)]
    pub fn tools_only() -> Self {
        Self {
            visit_directives: false,
            include_official_harness_directives: false,
            visit_items: false,
            visit_tool_call_args: false,
            visit_tool_result_output: false,
            visit_unsigned_thinking: false,
            visit_tools: true,
            only_system_context: false,
            only_leading: false,
            fence_protection: FenceProtectionMode::FencedAndInline,
        }
    }

    pub fn with_fence_protection(mut self, mode: FenceProtectionMode) -> Self {
        self.fence_protection = mode;
        self
    }

    pub fn with_tool_call_args(mut self, enabled: bool) -> Self {
        self.visit_tool_call_args = enabled;
        self
    }

    pub fn with_tool_result_output(mut self, enabled: bool) -> Self {
        self.visit_tool_result_output = enabled;
        self
    }

    pub fn with_unsigned_thinking(mut self, enabled: bool) -> Self {
        self.visit_unsigned_thinking = enabled;
        self
    }

    pub fn with_official_harness_directives(mut self, enabled: bool) -> Self {
        self.include_official_harness_directives = enabled;
        self
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FlatTextVisitor {
    scope: TextVisitorScope,
}

impl FlatTextVisitor {
    pub fn new(scope: TextVisitorScope) -> Self {
        Self { scope }
    }

    /// Preserves COW: sections clone only when `f` returns `Cow::Owned`. Signed/sealed blocks are skipped.
    pub fn visit_draft<F>(&self, draft: &mut AttemptDraft, mut f: F) -> usize
    where
        F: FnMut(TextSlotKind, &str) -> Cow<'_, str>,
    {
        let mut modified_count = 0usize;

        if self.scope.visit_directives {
            let mut pending_edits: Vec<(usize, String)> = Vec::new();
            for (idx, dir) in draft.directives().iter().enumerate() {
                if !self.scope.include_official_harness_directives
                    && matches!(dir.origin, DirectiveOrigin::OfficialHarness(_))
                {
                    continue;
                }
                if self.scope.only_leading && dir.position != DirectivePos::Leading {
                    continue;
                }
                let slot = TextSlotKind::Directive {
                    index: idx,
                    origin: dir.origin,
                    position: dir.position,
                };
                let result = transform_with_protection(
                    &dir.text,
                    self.scope.fence_protection,
                    |masked_slice| f(slot, masked_slice),
                );
                if let Cow::Owned(new_text) = result {
                    pending_edits.push((idx, new_text));
                }
            }
            if !pending_edits.is_empty() {
                let dirs_mut = draft.directives_mut();
                for (idx, new_text) in pending_edits {
                    dirs_mut[idx].text = new_text;
                    modified_count += 1;
                }
            }
        }

        if self.scope.visit_items
            || self.scope.visit_tool_call_args
            || self.scope.visit_tool_result_output
            || self.scope.visit_unsigned_thinking
        {
            let first_assistant = draft.first_assistant_index();
            let items_len = draft.items().len();
            let leading_end = first_assistant.unwrap_or(items_len);

            let mut pending_item_edits: Vec<(usize, String)> = Vec::new();

            for (idx, item) in draft.items().iter().enumerate() {
                let is_leading = idx < leading_end;
                if self.scope.only_leading && !is_leading {
                    continue;
                }
                if self.scope.only_system_context && !item.is_system_context {
                    continue;
                }
                if item.readonly_protected {
                    continue;
                }

                match &item.block {
                    FlatBlock::Text {
                        text, signature, ..
                    } if self.scope.visit_items => {
                        if signature.is_some() {
                            continue;
                        }
                        let slot = TextSlotKind::ItemText {
                            index: idx,
                            turn_index: item.turn_index,
                            role: item.role,
                            is_system_context: item.is_system_context,
                            is_leading,
                        };
                        let res = transform_with_protection(
                            text,
                            self.scope.fence_protection,
                            |masked_slice| f(slot, masked_slice),
                        );
                        if let Cow::Owned(updated) = res {
                            pending_item_edits.push((idx, updated));
                        }
                    }
                    FlatBlock::Thinking {
                        text: Some(text),
                        signature: None,
                        sealed: None,
                    } if self.scope.visit_unsigned_thinking => {
                        let slot = TextSlotKind::UnsignedThinking {
                            index: idx,
                            turn_index: item.turn_index,
                        };
                        let res = transform_with_protection(
                            text,
                            self.scope.fence_protection,
                            |masked_slice| f(slot, masked_slice),
                        );
                        if let Cow::Owned(updated) = res {
                            pending_item_edits.push((idx, updated));
                        }
                    }
                    FlatBlock::ToolCall {
                        args_json,
                        signature,
                        ..
                    } if self.scope.visit_tool_call_args && !self.scope.only_system_context => {
                        if signature.is_some() {
                            continue;
                        }
                        // JSON string arguments do not use Markdown code fences.
                        let slot = TextSlotKind::ToolCallArgs {
                            index: idx,
                            turn_index: item.turn_index,
                        };
                        let res = transform_with_protection(
                            args_json,
                            FenceProtectionMode::None,
                            |masked_slice| f(slot, masked_slice),
                        );
                        if let Cow::Owned(updated) = res {
                            pending_item_edits.push((idx, updated));
                        }
                    }
                    FlatBlock::ToolResult { output_text, .. }
                        if self.scope.visit_tool_result_output
                            && !self.scope.only_system_context =>
                    {
                        let slot = TextSlotKind::ToolResultOutput {
                            index: idx,
                            turn_index: item.turn_index,
                            is_leading,
                        };
                        let res = transform_with_protection(
                            output_text,
                            self.scope.fence_protection,
                            |masked_slice| f(slot, masked_slice),
                        );
                        if let Cow::Owned(updated) = res {
                            pending_item_edits.push((idx, updated));
                        }
                    }
                    _ => {}
                }
            }

            if !pending_item_edits.is_empty() {
                let items_mut = draft.items_mut();
                for (idx, updated) in pending_item_edits {
                    match &mut items_mut[idx].block {
                        FlatBlock::Text { text, .. } => *text = updated,
                        FlatBlock::Thinking { text, .. } => *text = Some(updated),
                        FlatBlock::ToolCall { args_json, .. } => *args_json = updated,
                        FlatBlock::ToolResult { output_text, .. } => *output_text = updated,
                        FlatBlock::Media(_) | FlatBlock::InlineToolOp(_) => {}
                    }
                    modified_count += 1;
                }
            }
        }

        if self.scope.visit_tools && !self.scope.only_system_context && !self.scope.only_leading {
            let mut pending_tool_edits: Vec<(usize, String)> = Vec::new();
            for (t_idx, tool) in draft.tools().iter().enumerate() {
                let Some(desc) = tool.description.as_deref() else {
                    continue;
                };
                let slot = TextSlotKind::ToolDescription { tool_index: t_idx };
                let res =
                    transform_with_protection(desc, self.scope.fence_protection, |masked_slice| {
                        f(slot, masked_slice)
                    });
                if let Cow::Owned(updated) = res {
                    pending_tool_edits.push((t_idx, updated));
                }
            }
            if !pending_tool_edits.is_empty() {
                let tools_mut = draft.tools_mut();
                for (t_idx, updated) in pending_tool_edits {
                    tools_mut[t_idx].description = Some(updated);
                    modified_count += 1;
                }
            }
        }

        modified_count
    }
}
