use crate::canvas::{FontStyle, Rect, SurfaceCanvas};
use crate::ide_state::{FocusTarget, HitAction, IdeApplicationState, SettingsFlow};

fn blend_rgb(bg: u32, fg: u32, alpha: f32) -> u32 {
    let a = alpha.clamp(0.0, 1.0);
    let r = (((bg >> 16) & 0xFF) as f32 * (1.0 - a) + ((fg >> 16) & 0xFF) as f32 * a) as u32;
    let g = (((bg >> 8) & 0xFF) as f32 * (1.0 - a) + ((fg >> 8) & 0xFF) as f32 * a) as u32;
    let b = ((bg & 0xFF) as f32 * (1.0 - a) + (fg & 0xFF) as f32 * a) as u32;
    (r << 16) | (g << 8) | b
}
use crate::ide_tools::{parse_http_file, HttpRequestSpec};
use crate::test_runner::{TestCaseStatus, TestFilterMode};
use crate::text_input::TextInputField;
use ide_core::{IdeAction, PluginRegistry, ToolWindowId};
use ide_git::{ConflictResolution, ThreeWayMergeState};
use ide_lsp::{
    apply_lsp_text_edits, compute_fallback_code_actions, compute_fallback_completions,
    compute_fallback_inlay_hints, compute_fallback_signature_help,
    format_source_with_external_formatter, LspCodeAction, LspCompletionItem, LspCompletionKind,
    LspInlayHint, LspSignatureHelp, LspWorkspaceEdit,
};
use ide_search::{
    replace_in_files, scan_workspace_todos, ReplaceInFilesSummary, SearchInFilesOptions, TodoItem,
    TodoTag,
};
use ide_vfs::{LocalHistoryEntry, TextBuffer};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SplitOrientation {
    #[default]
    None,
    Right,
    Down,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CompletionPopupState {
    pub path: PathBuf,
    pub line_0: usize,
    pub start_col_0: usize,
    pub items: Vec<LspCompletionItem>,
    pub selected_idx: usize,
    pub scroll: usize,
    pub source_label: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SignatureHelpPopupState {
    pub path: PathBuf,
    pub line_0: usize,
    pub col_0: usize,
    pub help: LspSignatureHelp,
    pub source_label: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CodeActionsPopupState {
    pub path: PathBuf,
    pub line_0: usize,
    pub actions: Vec<LspCodeAction>,
    pub selected_idx: usize,
    pub source_label: String,
}

#[derive(Debug, Clone)]
pub struct LocalHistoryModalState {
    pub path: PathBuf,
    pub entries: Vec<LocalHistoryEntry>,
    pub selected_idx: usize,
}

#[derive(Debug, Clone)]
pub struct ReplaceInFilesModalState {
    pub find_input: TextInputField,
    pub replace_input: TextInputField,
    pub glob_input: TextInputField,
    pub active_field: u8, // 0=find, 1=replace, 2=glob
    pub case_sensitive: bool,
    pub use_regex: bool,
    pub whole_word: bool,
    pub preview_summary: Option<ReplaceInFilesSummary>,
    pub status_msg: String,
}

impl Default for ReplaceInFilesModalState {
    fn default() -> Self {
        Self {
            find_input: TextInputField::single_line(),
            replace_input: TextInputField::single_line(),
            glob_input: TextInputField::single_line(),
            active_field: 0,
            case_sensitive: false,
            use_regex: false,
            whole_word: false,
            preview_summary: None,
            status_msg: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThreeWayMergeModalState {
    pub merge: ThreeWayMergeState,
    pub selected_hunk: usize,
    pub scroll_line: usize,
    pub status_msg: String,
}

#[derive(Debug, Clone, Default)]
pub struct TodoPanelState {
    pub items: Vec<TodoItem>,
    pub filter_tag: Option<TodoTag>,
    pub scroll: usize,
    pub scanned_once: bool,
}

impl IdeApplicationState {
    // ========================================================================
    // P0-1 & P0-3: LSP Completion / Signature Help / Quick Fix / Rename / Format / Inlay Hints
    // ========================================================================

    pub fn trigger_code_completion(&mut self, explicit: bool) {
        if self.open_buffers.is_empty() {
            return;
        }
        let (path, lang, line_0, col_0, text, prefix_start) = {
            let buf = self.active_buffer();
            if buf.is_large_file() {
                return;
            }
            let line_str = buf.line_text(buf.cursor_line);
            let chars: Vec<char> = line_str.chars().collect();
            let col = buf.cursor_col.min(chars.len());
            let mut start = col;
            while start > 0 && (chars[start - 1].is_alphanumeric() || chars[start - 1] == '_') {
                start -= 1;
            }
            (
                buf.path.clone(),
                buf.language,
                buf.cursor_line,
                col,
                buf.text(),
                start,
            )
        };

        let extra_syms = self.collect_workspace_completion_symbols(160);
        let fallback_items =
            compute_fallback_completions(&text, lang, line_0, col_0, &extra_syms);

        if !fallback_items.is_empty() {
            self.completion_popup = Some(CompletionPopupState {
                path: path.clone(),
                line_0,
                start_col_0: prefix_start,
                items: fallback_items,
                selected_idx: 0,
                scroll: 0,
                source_label: "IntelliSense".to_string(),
            });
        } else if explicit {
            self.completion_popup = None;
            self.status_notification = self
                .tr("当前位置没有可用的补全项", "No completion items at cursor")
                .to_string();
        }

        if self.lsp_hub.live_lsp_enabled && lang.supports_symbol_indexing() {
            if let Some(req_id) = self
                .lsp_hub
                .request_completion(&path, lang, line_0, col_0, &text, None)
            {
                self.pending_lsp_completion_req = Some((req_id, path, line_0, prefix_start));
            }
        }
    }

    pub fn accept_active_completion(&mut self) -> bool {
        let Some(popup) = self.completion_popup.take() else {
            return false;
        };
        let Some(item) = popup.items.get(popup.selected_idx) else {
            return false;
        };
        if self.open_buffers.is_empty() {
            return false;
        }
        let insert_text = item.insert_text.clone();
        let line_0 = popup.line_0;
        let start_col = popup.start_col_0;
        {
            let buf = self.active_buffer_mut();
            let cur_col = buf.cursor_col.max(start_col);
            buf.replace_range_on_line(line_0, start_col, cur_col, &insert_text);
            buf.set_cursor(line_0, start_col + insert_text.chars().count(), false);
        }
        self.invalidate_active_inlay_hints();
        self.refresh_active_buffer_diagnostics();
        self.touch_caret_activity();
        if insert_text.ends_with('(') {
            self.trigger_signature_help();
        }
        true
    }

    pub fn completion_popup_move(&mut self, delta: i32) {
        let Some(popup) = self.completion_popup.as_mut() else {
            return;
        };
        if popup.items.is_empty() {
            return;
        }
        let len = popup.items.len() as i32;
        let next = (popup.selected_idx as i32 + delta).rem_euclid(len) as usize;
        popup.selected_idx = next;
        let max_vis = 8usize;
        if popup.selected_idx < popup.scroll {
            popup.scroll = popup.selected_idx;
        } else if popup.selected_idx >= popup.scroll + max_vis {
            popup.scroll = popup.selected_idx + 1 - max_vis;
        }
    }

    pub fn trigger_signature_help(&mut self) {
        if self.open_buffers.is_empty() {
            return;
        }
        let (path, lang, line_0, col_0, text) = {
            let buf = self.active_buffer();
            if buf.is_large_file() {
                return;
            }
            (
                buf.path.clone(),
                buf.language,
                buf.cursor_line,
                buf.cursor_col,
                buf.text(),
            )
        };
        if let Some(help) = compute_fallback_signature_help(&text, lang, line_0, col_0) {
            self.signature_help_popup = Some(SignatureHelpPopupState {
                path: path.clone(),
                line_0,
                col_0,
                help,
                source_label: "Signature".to_string(),
            });
        } else {
            self.signature_help_popup = None;
        }
        if self.lsp_hub.live_lsp_enabled && lang.supports_symbol_indexing() {
            if let Some(req_id) = self
                .lsp_hub
                .request_signature_help(&path, lang, line_0, col_0, &text)
            {
                self.pending_lsp_signature_req = Some((req_id, path, line_0, col_0));
            }
        }
    }

    pub fn trigger_code_actions_popup(&mut self) {
        if self.open_buffers.is_empty() {
            return;
        }
        let (path, lang, line_0, col_0, text) = {
            let buf = self.active_buffer();
            (
                buf.path.clone(),
                buf.language,
                buf.cursor_line,
                buf.cursor_col,
                buf.text(),
            )
        };
        let line_diags: Vec<_> = self
            .lsp_hub
            .diagnostics
            .iter()
            .filter(|d| d.file_path == path && d.line == line_0 + 1)
            .cloned()
            .collect();
        let mut actions = compute_fallback_code_actions(&path, &text, lang, line_0, &line_diags);
        // 永远附加一个 AI 辅助修复项，保持 IDEA + AI 双体验
        actions.push(LspCodeAction {
            title: self
                .tr("✨ 交给 AI 助手修复 / 重构当前行", "✨ Ask AI Assistant to Fix / Refactor Line")
                .to_string(),
            kind: "ai.quickfix".to_string(),
            is_preferred: false,
            edit: None,
        });

        self.code_actions_popup = Some(CodeActionsPopupState {
            path: path.clone(),
            line_0,
            actions,
            selected_idx: 0,
            source_label: "Quick Fix".to_string(),
        });

        if self.lsp_hub.live_lsp_enabled && lang.supports_symbol_indexing() {
            if let Some(req_id) = self
                .lsp_hub
                .request_code_actions(&path, lang, line_0, col_0, line_0, col_0, &text)
            {
                self.pending_lsp_code_actions_req = Some((req_id, path, line_0));
            }
        }
    }

    pub fn apply_selected_code_action(&mut self, idx: usize) -> bool {
        let Some(popup) = self.code_actions_popup.take() else {
            return false;
        };
        let Some(action) = popup.actions.get(idx) else {
            return false;
        };
        if action.kind == "ai.quickfix" {
            self.send_diagnostics_to_agent();
            return true;
        }
        if let Some(edit) = &action.edit {
            let changed = self.apply_lsp_workspace_edit(edit);
            self.status_notification = format!(
                "{}: {} ({} {})",
                self.tr("已应用快速修复", "Applied Quick Fix"),
                action.title,
                changed,
                self.tr("个文件", "file(s)")
            );
            return true;
        }
        false
    }

    pub fn apply_lsp_workspace_edit(&mut self, edit: &LspWorkspaceEdit) -> usize {
        let mut modified_files = 0usize;
        for (path, edits) in &edit.changes {
            if edits.is_empty() {
                continue;
            }
            if let Some(buf) = self.open_buffers.iter_mut().find(|b| b.path == *path) {
                let before = buf.text();
                let updated = apply_lsp_text_edits(&before, edits);
                if updated != before {
                    let line_cnt = buf.line_count().max(1);
                    buf.replace_line_range(0, line_cnt - 1, &updated);
                    modified_files += 1;
                }
            } else if let Ok(before) = fs::read_to_string(path) {
                let updated = apply_lsp_text_edits(&before, edits);
                if updated != before && fs::write(path, &updated).is_ok() {
                    modified_files += 1;
                }
            }
        }
        if modified_files > 0 {
            self.invalidate_active_inlay_hints();
            self.refresh_active_buffer_diagnostics();
            self.touch_caret_activity();
        }
        modified_files
    }

    pub fn reformat_active_buffer_smart(&mut self) {
        if self.open_buffers.is_empty() {
            return;
        }
        let (path, lang, text) = {
            let buf = self.active_buffer();
            (buf.path.clone(), buf.language, buf.text())
        };
        // 1) 优先尝试真实外部格式化器 (rustfmt / prettier / ruff / gofmt / clang-format)
        if let Ok((formatted, tool_name)) = format_source_with_external_formatter(
            &path,
            lang,
            &text,
            self.tab_size as usize,
            self.use_tab_char,
        ) {
            if formatted != text {
                let buf = self.active_buffer_mut();
                let line_cnt = buf.line_count().max(1);
                buf.replace_line_range(0, line_cnt - 1, &formatted);
                let _ = buf.save();
            }
            self.record_active_local_history("Format Code");
            self.refresh_active_buffer_diagnostics();
            self.status_notification = format!(
                "{} ({tool_name})",
                self.tr("已完成代码格式化", "Formatted code with")
            );
            return;
        }
        // 2) 若有实时 LSP，也发一份 formatting 请求
        if self.lsp_hub.live_lsp_enabled && lang.supports_symbol_indexing() {
            if let Some(req_id) = self.lsp_hub.request_formatting(
                &path,
                lang,
                &text,
                self.tab_size as u32,
                !self.use_tab_char,
            ) {
                self.pending_lsp_format_req = Some((req_id, path.clone()));
            }
        }
        // 3) 内置安全格式化回退
        self.active_buffer_mut().reformat_basic();
        let _ = self.active_buffer_mut().save();
        self.record_active_local_history("Format Code");
        self.refresh_active_buffer_diagnostics();
        self.status_notification = self
            .tr("已完成代码格式化 (Built-in)", "Formatted code (Built-in)")
            .to_string();
    }

    pub fn ensure_inlay_hints_cached(
        &mut self,
        path: &Path,
        rev: usize,
        lang: ide_core::LanguageId,
        start_line: usize,
        end_line: usize,
    ) {
        if !self.inlay_hints_enabled || self.open_buffers.is_empty() {
            return;
        }
        if self.wakeup_enabled
            && self.pending_inlay_hints_refresh
            && self.last_input_activity.elapsed() < std::time::Duration::from_millis(220)
            && self
                .cached_inlay_hints
                .as_ref()
                .is_some_and(|(p, _, s, e, _)| p == path && start_line >= *s && end_line <= *e)
        {
            return;
        }
        let needs_recompute = self
            .cached_inlay_hints
            .as_ref()
            .map(|(p, r, s, e, _)| p != path || *r != rev || start_line < *s || end_line > *e)
            .unwrap_or(true);
        if !needs_recompute && !self.pending_inlay_hints_refresh {
            return;
        }
        self.pending_inlay_hints_refresh = false;
        let buf = self.active_buffer();
        if buf.is_large_file() || buf.len_bytes() > 512 * 1024 {
            self.cached_inlay_hints = Some((path.to_path_buf(), rev, 0, usize::MAX, Vec::new()));
            return;
        }
        // 缓存宽窗口（可视区上下各预留缓冲行），避免每次滚轮滚动都克隆全文并向 Vue/TS LSP 狂发 inlayHint 请求
        let win_start = start_line.saturating_sub(48);
        let win_end = end_line
            .saturating_add(96)
            .min(buf.line_count().saturating_sub(1));
        let text = buf.text();
        let hints = compute_fallback_inlay_hints(&text, lang, win_start, win_end);
        self.cached_inlay_hints = Some((path.to_path_buf(), rev, win_start, win_end, hints));
        if self.lsp_hub.live_lsp_enabled && lang.supports_symbol_indexing() {
            let _ = self
                .lsp_hub
                .request_inlay_hints(path, lang, win_start, win_end, &text);
        }
    }

    pub fn invalidate_active_inlay_hints(&mut self) {
        if self.wakeup_enabled && self.cached_inlay_hints.is_some() {
            self.pending_inlay_hints_refresh = true;
        } else {
            self.cached_inlay_hints = None;
            self.pending_inlay_hints_refresh = false;
        }
    }

    pub fn inlay_hints_for_line(&self, path: &Path, line_0: usize) -> Vec<LspInlayHint> {
        if !self.inlay_hints_enabled {
            return Vec::new();
        }
        let Some((p, _, _, _, hints)) = &self.cached_inlay_hints else {
            return Vec::new();
        };
        if p != path {
            return Vec::new();
        }
        hints
            .iter()
            .filter(|h| h.line_0 == line_0)
            .cloned()
            .collect()
    }

    fn collect_workspace_completion_symbols(&self, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(guard) = self.workspace_files_cache_read() {
            if let Some(files) = guard.as_ref() {
                for f in files {
                    for s in &f.symbols {
                        out.push(s.name.clone());
                        if out.len() >= limit {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }

    // ========================================================================
    // P1-4: Local History & File Watcher
    // ========================================================================

    pub fn record_active_local_history(&self, label: &str) {
        if self.open_buffers.is_empty() {
            return;
        }
        let buf = self.active_buffer();
        if buf.is_large_file() {
            return;
        }
        let _ = self
            .local_history_store
            .record_snapshot(&buf.path, label, &buf.text());
    }

    pub fn open_local_history_modal(&mut self) {
        if self.open_buffers.is_empty() {
            return;
        }
        let path = self.active_buffer().path.clone();
        self.record_active_local_history("Current Snapshot");
        let entries = self.local_history_store.list_snapshots(&path);
        self.local_history_modal = Some(LocalHistoryModalState {
            path,
            entries,
            selected_idx: 0,
        });
        self.focus = FocusTarget::LocalHistoryModal;
    }

    pub fn restore_selected_local_history(&mut self) {
        let Some(modal) = self.local_history_modal.clone() else {
            return;
        };
        let Some(entry) = modal.entries.get(modal.selected_idx) else {
            return;
        };
        if let Some(buf) = self.open_buffers.iter_mut().find(|b| b.path == modal.path) {
            let line_cnt = buf.line_count().max(1);
            buf.replace_line_range(0, line_cnt - 1, &entry.content);
            let _ = buf.save();
        }
        self.local_history_modal = None;
        self.focus = FocusTarget::Editor;
        self.refresh_active_buffer_diagnostics();
        self.status_notification = format!(
            "{}: {}",
            self.tr("已恢复本地历史版本", "Restored Local History snapshot"),
            entry.label
        );
    }

    pub fn poll_file_watcher_updates(&mut self) -> bool {
        let Some(watcher) = &self.file_watcher else {
            return false;
        };
        let Some(ev) = watcher.poll_events() else {
            return false;
        };
        let mut changed = false;
        if ev.structure_changed {
            self.project_tree.refresh();
            self.git_engine.request_refresh();
            changed = true;
        }
        for mod_path in &ev.modified {
            if let Some(buf) = self.open_buffers.iter_mut().find(|b| b.path == *mod_path) {
                if let Ok(reloaded) = buf.reload_from_disk() {
                    if reloaded {
                        changed = true;
                    } else if buf.external_modified_on_disk {
                        changed = true;
                    }
                }
            }
        }
        if !ev.modified.is_empty() {
            self.git_engine.request_refresh();
        }
        changed
    }

    // ========================================================================
    // P1-6: 3-Way Git Merge Conflict Resolver
    // ========================================================================

    pub fn open_three_way_merge_modal(&mut self, target_path: Option<PathBuf>) {
        let rel = target_path
            .or_else(|| self.git_engine.conflicted_files.first().cloned())
            .or_else(|| self.open_buffers.get(self.active_tab).map(|b| b.path.clone()));
        let Some(path) = rel else {
            self.status_notification = self
                .tr("当前没有检测到冲突文件", "No conflicted file found to merge")
                .to_string();
            return;
        };
        match self.git_engine.load_three_way_merge(&path) {
            Ok(merge) => {
                let status_msg = if merge.hunks.is_empty() {
                    self.tr(
                        "当前文件未检测到冲突标记，可直接对比 Base / Local / Remote",
                        "No conflict markers found; comparing Base / Local / Remote",
                    )
                    .to_string()
                } else {
                    format!(
                        "{} {}",
                        merge.hunks.len(),
                        self.tr("处冲突块待解决", "conflict hunk(s) to resolve")
                    )
                };
                self.three_way_merge_modal = Some(ThreeWayMergeModalState {
                    merge,
                    selected_hunk: 0,
                    scroll_line: 0,
                    status_msg,
                });
                self.focus = FocusTarget::ThreeWayMergeModal;
            }
            Err(err) => {
                self.status_notification = format!(
                    "{}: {err}",
                    self.tr("打开三方合并失败", "Failed to open 3-Way Merge")
                );
            }
        }
    }

    pub fn apply_three_way_merge_resolution_modal(&mut self) {
        let Some(state) = self.three_way_merge_modal.clone() else {
            return;
        };
        let merged = state.merge.build_merged_output();
        let rel = state.merge.relative_path.clone();
        let full = state.merge.full_path.clone();
        match self
            .git_engine
            .apply_three_way_merge_resolution(&rel, &merged, true)
        {
            Ok(()) => {
                if let Some(buf) = self.open_buffers.iter_mut().find(|b| b.path == full) {
                    let _ = buf.force_reload_from_disk();
                }
                self.three_way_merge_modal = None;
                self.focus = FocusTarget::Editor;
                self.status_notification = format!(
                    "{}: {}",
                    self.tr("已保存合并结果并暂存", "Applied merge & staged"),
                    rel.display()
                );
            }
            Err(err) => {
                if let Some(m) = self.three_way_merge_modal.as_mut() {
                    m.status_msg = format!("Error: {err}");
                }
            }
        }
    }

    // ========================================================================
    // P2-8: Bookmarks, TODO Scanner, HTTP Client, Replace in Files
    // ========================================================================

    pub fn toggle_bookmark_at_cursor(&mut self) {
        if self.open_buffers.is_empty() {
            return;
        }
        let (path, line_0, preview) = {
            let buf = self.active_buffer();
            (
                buf.path.clone(),
                buf.cursor_line,
                buf.line_text(buf.cursor_line).trim().to_string(),
            )
        };
        if let Some(idx) = self
            .bookmarks
            .iter()
            .position(|b| b.path == path && b.line_0 == line_0)
        {
            self.bookmarks.remove(idx);
            self.status_notification = format!(
                "{} L{}",
                self.tr("已移除书签", "Removed bookmark at"),
                line_0 + 1
            );
        } else {
            self.bookmarks.push(crate::ide_tools::BookmarkEntry {
                path,
                line_0,
                mnemonic: None,
                description: preview.chars().take(64).collect(),
            });
            self.status_notification = format!(
                "{} L{}",
                self.tr("已添加书签", "Added bookmark at"),
                line_0 + 1
            );
        }
        self.save_workspace_state();
    }

    pub fn has_bookmark_at(&self, path: &Path, line_0: usize) -> bool {
        self.bookmarks
            .iter()
            .any(|b| b.path == path && b.line_0 == line_0)
    }

    pub fn refresh_workspace_todos(&mut self) {
        if let Ok(items) = scan_workspace_todos(&self.workspace_root, 400) {
            let cnt = items.len();
            self.todo_panel.items = items;
            self.todo_panel.scanned_once = true;
            self.todo_panel.scroll = 0;
            self.status_notification = format!(
                "{} {cnt} {}",
                self.tr("TODO 扫描完成：共", "TODO scan complete:"),
                self.tr("条", "item(s)")
            );
        }
    }

    pub fn sync_http_requests_from_active_file(&mut self) {
        if let Some(buf) = self.open_buffers.get(self.active_tab) {
            let ext = buf
                .path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "http" || ext == "rest" {
                self.http_client.load_from_http_source(&buf.text());
            }
        }
    }

    pub fn send_http_request_at_line(&mut self, line_0: usize) {
        self.sync_http_requests_from_active_file();
        let req = self
            .http_client
            .requests_in_file
            .iter()
            .find(|r| r.line_0 == line_0)
            .cloned()
            .or_else(|| self.http_client.requests_in_file.first().cloned());
        if let Some(spec) = req {
            self.bottom_tool = Some(ToolWindowId::HttpClient);
            self.http_client.send_request(spec, self.wakeup_handle());
        }
    }

    pub fn open_replace_in_files_modal(&mut self) {
        if let Some(sel) = self.open_buffers.get(self.active_tab).and_then(|b| b.selected_text()) {
            if !sel.contains('\n') && !sel.trim().is_empty() {
                self.replace_in_files_modal.find_input.set_text(&sel);
            }
        }
        self.replace_in_files_modal.active_field = 0;
        self.focus = FocusTarget::ReplaceInFilesModal;
    }

    pub fn run_replace_in_files(&mut self, dry_run: bool) {
        let pattern = self.replace_in_files_modal.find_input.as_str().to_string();
        let replacement = self.replace_in_files_modal.replace_input.as_str().to_string();
        if pattern.is_empty() {
            self.replace_in_files_modal.status_msg = self
                .tr("请输入查找内容", "Please enter a search pattern")
                .to_string();
            return;
        }
        let opts = SearchInFilesOptions {
            case_sensitive: self.replace_in_files_modal.case_sensitive,
            use_regex: self.replace_in_files_modal.use_regex,
            whole_word: self.replace_in_files_modal.whole_word,
            file_glob: self.replace_in_files_modal.glob_input.as_str().to_string(),
        };
        match replace_in_files(&self.workspace_root, &pattern, &replacement, &opts, dry_run) {
            Ok(summary) => {
                if !dry_run {
                    for p in &summary.modified_paths {
                        if let Some(buf) = self.open_buffers.iter_mut().find(|b| b.path == *p) {
                            let _ = buf.force_reload_from_disk();
                        }
                    }
                    self.git_engine.request_refresh();
                }
                self.replace_in_files_modal.status_msg = if dry_run {
                    format!(
                        "Preview: {} match(es) across {} file(s)",
                        summary.total_replacements, summary.files_matched
                    )
                } else {
                    format!(
                        "Replaced {} occurrence(s) in {} file(s)",
                        summary.total_replacements, summary.files_modified
                    )
                };
                self.replace_in_files_modal.preview_summary = Some(summary);
            }
            Err(err) => {
                self.replace_in_files_modal.status_msg = format!("Error: {err}");
            }
        }
    }

    // ========================================================================
    // RENDERERS: Floating Popups (Completion, Signature Help, Quick Fix)
    // ========================================================================

    pub(crate) fn render_completion_popup(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
        win_h: i32,
    ) {
        let Some(popup) = self.completion_popup.clone() else {
            return;
        };
        if popup.items.is_empty() {
            return;
        }
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let max_vis = 8usize;
        let row_h = 24;
        let header_h = 22;
        let vis_count = popup.items.len().min(max_vis);
        let pw = 360.min((win_w - 24).max(200));
        let ph = header_h + (vis_count as i32) * row_h + 6;
        let px = self.ime_spot.0.clamp(12, (win_w - pw - 12).max(12));
        let py = if self.ime_spot.1 + ph + 8 <= win_h {
            self.ime_spot.1 + 2
        } else {
            (self.ime_spot.1 - ph - 24).max(40)
        };
        let rect = Rect::new(px, py, pw, ph);
        self.active_overlay_rects.push(rect);
        canvas.fill_rounded_rect(rect, 8, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 8, t.accent_blue, t.popup_bg);

        canvas.draw_text_styled(
            rect.x + 10,
            rect.y + 4,
            &format!("{} ({})", popup.source_label, popup.items.len()),
            t.text_muted,
            pw - 20,
            FontStyle::UiSmall,
        );

        let end = (popup.scroll + max_vis).min(popup.items.len());
        for (row_idx, item_idx) in (popup.scroll..end).enumerate() {
            let item = &popup.items[item_idx];
            let row_y = rect.y + header_h + (row_idx as i32) * row_h;
            let row_rect = Rect::new(rect.x + 4, row_y, pw - 8, row_h);
            let sel = item_idx == popup.selected_idx;
            let hov = !sel && row_rect.contains(hx, hy);
            if sel {
                canvas.fill_rounded_rect(row_rect, 5, t.editor_selection_bg);
            } else if hov {
                canvas.fill_rounded_rect(row_rect, 5, t.popup_hover_bg);
            }

            let badge_col = match item.kind {
                LspCompletionKind::Keyword => t.syn_keyword,
                LspCompletionKind::Function | LspCompletionKind::Method => t.syn_function,
                LspCompletionKind::Struct | LspCompletionKind::Class | LspCompletionKind::Enum => {
                    t.syn_type
                }
                LspCompletionKind::Field | LspCompletionKind::Property => t.syn_field_or_property,
                _ => t.accent_blue,
            };
            let badge_rect = Rect::new(row_rect.x + 6, row_y + 4, 24, 16);
            canvas.fill_rounded_rect(badge_rect, 4, blend_rgb(t.popup_bg, badge_col, 0.25));
            canvas.draw_text_centered(badge_rect, item.kind.badge(), badge_col, FontStyle::UiSmall);

            canvas.draw_text_ellipsis(
                row_rect.x + 36,
                row_y + 4,
                &item.label,
                if sel { 0xFFFFFF } else { t.text_primary },
                180,
                FontStyle::CodeMono,
            );
            if let Some(detail) = &item.detail {
                canvas.draw_text_ellipsis(
                    row_rect.x + 220,
                    row_y + 5,
                    detail,
                    t.text_muted,
                    row_rect.w - 228,
                    FontStyle::UiSmall,
                );
            }
            self.hit_regions
                .push((row_rect, HitAction::AcceptCompletionItem(item_idx)));
        }
    }

    pub(crate) fn render_signature_help_popup(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
    ) {
        let Some(sig_state) = self.signature_help_popup.clone() else {
            return;
        };
        let Some(sig) = sig_state.help.signatures.get(sig_state.help.active_signature) else {
            return;
        };
        let t = self.theme;
        let pw = (canvas.measure_text(&sig.label, FontStyle::CodeMono).0 + 28)
            .clamp(200, (win_w - 32).min(560));
        let ph = 30;
        let px = self.ime_spot.0.clamp(12, (win_w - pw - 12).max(12));
        let py = (self.ime_spot.1 - 54).max(40);
        let rect = Rect::new(px, py, pw, ph);
        canvas.fill_rounded_rect(rect, 6, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 6, t.syn_function, t.popup_bg);
        let active_param = sig
            .parameters
            .get(sig_state.help.active_parameter)
            .map(|p| p.label.as_str());
        let display = if let Some(ap) = active_param {
            format!("{}   [arg: {}]", sig.label, ap)
        } else {
            sig.label.clone()
        };
        canvas.draw_text_ellipsis(
            rect.x + 10,
            rect.y + 7,
            &display,
            t.text_primary,
            pw - 20,
            FontStyle::CodeMono,
        );
    }

    pub(crate) fn render_code_actions_popup(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
        win_h: i32,
    ) {
        let Some(popup) = self.code_actions_popup.clone() else {
            return;
        };
        if popup.actions.is_empty() {
            return;
        }
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let row_h = 26;
        let header_h = 24;
        let pw = 380.min((win_w - 24).max(220));
        let ph = header_h + (popup.actions.len().min(8) as i32) * row_h + 6;
        let px = self.ime_spot.0.clamp(12, (win_w - pw - 12).max(12));
        let py = if self.ime_spot.1 + ph + 8 <= win_h {
            self.ime_spot.1 + 4
        } else {
            (self.ime_spot.1 - ph - 24).max(40)
        };
        let rect = Rect::new(px, py, pw, ph);
        self.active_overlay_rects.push(rect);
        canvas.fill_rounded_rect(rect, 8, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 8, t.warning_yellow, t.popup_bg);
        canvas.draw_text_styled(
            rect.x + 10,
            rect.y + 5,
            self.tr("💡 快速修复与上下文动作 (Alt+Enter)", "💡 Quick Fix & Context Actions"),
            t.warning_yellow,
            pw - 20,
            FontStyle::UiSmall,
        );

        for (idx, act) in popup.actions.iter().take(8).enumerate() {
            let row_y = rect.y + header_h + (idx as i32) * row_h;
            let row_rect = Rect::new(rect.x + 4, row_y, pw - 8, row_h);
            let sel = idx == popup.selected_idx;
            let hov = !sel && row_rect.contains(hx, hy);
            if sel {
                canvas.fill_rounded_rect(row_rect, 5, t.editor_selection_bg);
            } else if hov {
                canvas.fill_rounded_rect(row_rect, 5, t.popup_hover_bg);
            }
            canvas.draw_text_ellipsis(
                row_rect.x + 10,
                row_y + 5,
                &act.title,
                if sel { 0xFFFFFF } else { t.text_primary },
                row_rect.w - 20,
                FontStyle::UiRegular,
            );
            self.hit_regions
                .push((row_rect, HitAction::ApplyCodeAction(idx)));
        }
    }

    // ========================================================================
    // RENDERER: Secondary Split Editor Pane (Split Right / Split Down)
    // ========================================================================

    pub(crate) fn render_secondary_split_editor(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
    ) {
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        canvas.fill_rect(rect, t.editor_bg);
        canvas.stroke_rect_border(rect, t.border_color);

        let header = Rect::new(rect.x + 1, rect.y + 1, (rect.w - 2).max(20), 30);
        canvas.fill_rect(header, t.tab_inactive_bg);

        let split_idx = self
            .split_tab_idx
            .min(self.open_buffers.len().saturating_sub(1));
        self.split_tab_idx = split_idx;

        let title = self
            .open_buffers
            .get(split_idx)
            .and_then(|b| b.path.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("Split View")
            .to_string();
        canvas.draw_text_ellipsis(
            header.x + 10,
            header.y + 7,
            &format!("◫ {title}"),
            t.text_primary,
            (header.w - 110).max(40),
            FontStyle::UiBold,
        );

        let next_btn = Rect::new(header.x + header.w - 86, header.y + 4, 48, 22);
        let close_btn = Rect::new(header.x + header.w - 32, header.y + 4, 24, 22);
        canvas.fill_rounded_rect(
            next_btn,
            4,
            if next_btn.contains(hx, hy) {
                t.popup_hover_bg
            } else {
                t.panel_bg
            },
        );
        canvas.draw_text_centered(next_btn, "Tab ▸", t.text_secondary, FontStyle::UiSmall);
        self.hit_regions
            .push((next_btn, HitAction::CycleSplitEditorTab));

        canvas.fill_rounded_rect(
            close_btn,
            4,
            if close_btn.contains(hx, hy) {
                t.breakpoint_red
            } else {
                t.panel_bg
            },
        );
        canvas.draw_text_centered(close_btn, "×", t.text_primary, FontStyle::UiSmall);
        self.hit_regions
            .push((close_btn, HitAction::ExecuteIdeAction(IdeAction::CloseSplitEditor)));

        let Some(buf) = self.open_buffers.get(split_idx) else {
            return;
        };
        let body_y = header.y + header.h + 2;
        let line_h = 20;
        let max_vis = ((rect.y + rect.h - body_y - 4) / line_h).max(1) as usize;
        let total = buf.line_count();
        let scroll = self.split_scroll_line.min(total.saturating_sub(max_vis));
        let lines: Vec<(usize, String)> = (scroll..(scroll + max_vis).min(total))
            .map(|l| (l, buf.line_text(l)))
            .collect();

        for (i, (line_no, text)) in lines.iter().enumerate() {
            let y = body_y + (i as i32) * line_h;
            canvas.draw_text_styled(
                rect.x + 8,
                y + 2,
                &format!("{:>4}", line_no + 1),
                t.text_muted,
                40,
                FontStyle::CodeMono,
            );
            canvas.draw_text_ellipsis(
                rect.x + 54,
                y + 2,
                text,
                t.text_primary,
                (rect.w - 64).max(20),
                FontStyle::CodeMono,
            );
        }
    }

    // ========================================================================
    // RENDERERS: New Tool Windows (Bookmarks, Tests, TODO, HTTP, Database, Services/Remote)
    // ========================================================================

    pub(crate) fn render_bookmarks_tool_window(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
    ) {
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let hdr = Rect::new(rect.x + 8, rect.y + 8, rect.w - 16, 26);
        let toggle_btn = Rect::new(hdr.x, hdr.y, hdr.w, 24);
        canvas.stroke_rounded_rect(
            toggle_btn,
            5,
            if toggle_btn.contains(hx, hy) {
                t.accent_blue
            } else {
                t.border_color
            },
            t.editor_bg,
        );
        canvas.draw_text_centered(
            toggle_btn,
            self.tr("★ 切换当前行书签 (F11)", "★ Toggle Bookmark (F11)"),
            t.accent_blue,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((toggle_btn, HitAction::ExecuteIdeAction(IdeAction::ToggleBookmark)));

        let mut y = hdr.y + 34;
        if self.bookmarks.is_empty() {
            canvas.draw_text_ellipsis(
                rect.x + 12,
                y,
                self.tr("暂无书签，按 F11 在编辑器中添加", "No bookmarks yet. Press F11 in editor."),
                t.text_muted,
                rect.w - 24,
                FontStyle::UiSmall,
            );
            return;
        }
        let items = self.bookmarks.clone();
        for (idx, bm) in items.iter().enumerate() {
            if y + 36 > rect.y + rect.h - 6 {
                break;
            }
            let row = Rect::new(rect.x + 6, y, rect.w - 12, 34);
            let hov = row.contains(hx, hy);
            if hov {
                canvas.fill_rounded_rect(row, 5, t.popup_hover_bg);
            }
            let fname = bm
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            canvas.draw_text_ellipsis(
                row.x + 8,
                row.y + 3,
                &format!("★ {fname}:{}", bm.line_0 + 1),
                t.warning_yellow,
                row.w - 36,
                FontStyle::UiSmall,
            );
            canvas.draw_text_ellipsis(
                row.x + 8,
                row.y + 18,
                &bm.description,
                t.text_secondary,
                row.w - 36,
                FontStyle::CodeMono,
            );
            self.hit_regions
                .push((row, HitAction::OpenFileAtLine(bm.path.clone(), Some(bm.line_0 + 1))));

            let del = Rect::new(row.x + row.w - 22, row.y + 6, 18, 18);
            canvas.draw_text_centered(del, "×", t.text_muted, FontStyle::UiSmall);
            self.hit_regions
                .push((del, HitAction::RemoveBookmark(idx)));
            y += 38;
        }
    }

    pub(crate) fn render_tests_tool_window(
        &mut self,
        canvas: &mut SurfaceCanvas,
        content_rect: Rect,
    ) {
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let tb = Rect::new(content_rect.x + 6, content_rect.y + 4, content_rect.w - 12, 28);
        canvas.fill_rounded_rect(tb, 5, t.panel_bg);

        let (passed, failed, ignored) = self.test_runner.counts();
        let mut bx = tb.x + 6;
        for (lbl, bw, act, col) in [
            (
                if self.test_runner.is_running {
                    self.tr("⏳ 运行中...", "⏳ Running...")
                } else {
                    self.tr("▶ 运行全部测试", "▶ Run All")
                },
                104,
                HitAction::TestRunnerRunAll,
                t.run_green,
            ),
            (
                self.tr("↻ 重跑失败", "↻ Rerun Failed"),
                92,
                HitAction::TestRunnerRerunFailed,
                t.warning_yellow,
            ),
            (
                self.tr("■ 停止", "■ Stop"),
                62,
                HitAction::TestRunnerStop,
                t.breakpoint_red,
            ),
            (
                self.tr("全部", "All"),
                46,
                HitAction::TestRunnerSetFilter(0),
                if self.test_runner.filter == TestFilterMode::All {
                    t.accent_blue
                } else {
                    t.text_muted
                },
            ),
            (
                self.tr("失败", "Failed"),
                52,
                HitAction::TestRunnerSetFilter(1),
                if self.test_runner.filter == TestFilterMode::FailedOnly {
                    t.breakpoint_red
                } else {
                    t.text_muted
                },
            ),
            (
                self.tr("通过", "Passed"),
                52,
                HitAction::TestRunnerSetFilter(2),
                if self.test_runner.filter == TestFilterMode::PassedOnly {
                    t.run_green
                } else {
                    t.text_muted
                },
            ),
        ] {
            let b = Rect::new(bx, tb.y + 3, bw, 22);
            canvas.stroke_rounded_rect(
                b,
                4,
                if b.contains(hx, hy) { col } else { t.border_color },
                t.window_bg,
            );
            canvas.draw_text_centered(b, lbl, col, FontStyle::UiSmall);
            self.hit_regions.push((b, act));
            bx += bw + 6;
        }

        let summary = format!(
            "[{}]  ✓ {passed}  ✕ {failed}  ⊘ {ignored}",
            self.test_runner.framework.label()
        );
        canvas.draw_text_ellipsis(
            bx + 8,
            tb.y + 7,
            &summary,
            t.text_secondary,
            (tb.x + tb.w - bx - 14).max(40),
            FontStyle::UiSmall,
        );

        let body_y = tb.y + tb.h + 6;
        let body_h = (content_rect.y + content_rect.h - body_y - 4).max(30);
        let left_w = ((content_rect.w * 42) / 100).clamp(180, 420);
        let left_rect = Rect::new(content_rect.x + 6, body_y, left_w, body_h);
        let right_rect = Rect::new(
            left_rect.x + left_w + 8,
            body_y,
            (content_rect.w - left_w - 20).max(80),
            body_h,
        );
        canvas.fill_rounded_rect(left_rect, 5, t.panel_bg);
        canvas.fill_rounded_rect(right_rect, 5, t.window_bg);

        let vis_indices = self.test_runner.visible_case_indices();
        let mut cy = left_rect.y + 6;
        if vis_indices.is_empty() {
            canvas.draw_text_ellipsis(
                left_rect.x + 10,
                cy,
                if self.test_runner.last_status_message.is_empty() {
                    self.tr("点击「运行全部测试」执行工作区测试套件", "Click Run All to execute workspace test suite")
                } else {
                    &self.test_runner.last_status_message
                },
                t.text_muted,
                left_rect.w - 20,
                FontStyle::UiSmall,
            );
        } else {
            for &case_idx in vis_indices.iter().skip(self.test_runner.scroll_list) {
                if cy + 22 > left_rect.y + left_rect.h - 4 {
                    break;
                }
                let c = &self.test_runner.cases[case_idx];
                let row = Rect::new(left_rect.x + 4, cy, left_rect.w - 8, 21);
                let sel = self.test_runner.selected_case_idx == Some(case_idx);
                if sel {
                    canvas.fill_rounded_rect(row, 4, t.editor_selection_bg);
                } else if row.contains(hx, hy) {
                    canvas.fill_rounded_rect(row, 4, t.popup_hover_bg);
                }
                let col = match c.status {
                    TestCaseStatus::Passed => t.run_green,
                    TestCaseStatus::Failed => t.breakpoint_red,
                    TestCaseStatus::Ignored => t.warning_yellow,
                    _ => t.accent_blue,
                };
                canvas.draw_text_ellipsis(
                    row.x + 6,
                    row.y + 3,
                    &format!("{} {}::{}", c.status.badge(), c.suite, c.name),
                    if sel { 0xFFFFFF } else { col },
                    row.w - 12,
                    FontStyle::CodeMono,
                );
                self.hit_regions
                    .push((row, HitAction::TestRunnerSelectCase(case_idx)));
                cy += 22;
            }
        }

        // 右侧输出与失败堆栈跳转
        let mut oy = right_rect.y + 6;
        if let Some(sel_idx) = self.test_runner.selected_case_idx {
            if let Some(c) = self.test_runner.cases.get(sel_idx).cloned() {
                if let Some((fpath, fline)) = &c.failure_location {
                    let jump_btn = Rect::new(right_rect.x + 8, oy, right_rect.w - 16, 22);
                    canvas.fill_rounded_rect(jump_btn, 4, blend_rgb(t.window_bg, t.breakpoint_red, 0.25));
                    canvas.draw_text_ellipsis(
                        jump_btn.x + 8,
                        jump_btn.y + 3,
                        &format!("↗ Jump to failure: {}:{}", fpath.display(), fline + 1),
                        t.breakpoint_red,
                        jump_btn.w - 16,
                        FontStyle::UiSmall,
                    );
                    self.hit_regions.push((
                        jump_btn,
                        HitAction::OpenFileAtLine(fpath.clone(), Some(fline + 1)),
                    ));
                    oy += 26;
                }
            }
        }
        for line in self
            .test_runner
            .raw_output
            .iter()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if oy + 18 > right_rect.y + right_rect.h - 4 {
                break;
            }
            let col = if line.contains("FAILED") || line.contains("panicked") {
                t.breakpoint_red
            } else if line.contains("... ok") || line.contains("PASSED") {
                t.run_green
            } else {
                t.text_secondary
            };
            canvas.draw_text_ellipsis(
                right_rect.x + 8,
                oy,
                line,
                col,
                right_rect.w - 16,
                FontStyle::CodeMono,
            );
            oy += 18;
        }
    }

    pub(crate) fn render_todo_tool_window(
        &mut self,
        canvas: &mut SurfaceCanvas,
        content_rect: Rect,
    ) {
        if !self.todo_panel.scanned_once {
            self.refresh_workspace_todos();
        }
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let tb = Rect::new(content_rect.x + 6, content_rect.y + 4, content_rect.w - 12, 28);
        canvas.fill_rounded_rect(tb, 5, t.panel_bg);

        let mut bx = tb.x + 6;
        let ref_btn = Rect::new(bx, tb.y + 3, 76, 22);
        canvas.stroke_rounded_rect(ref_btn, 4, t.border_color, t.window_bg);
        canvas.draw_text_centered(
            ref_btn,
            self.tr("↻ 重新扫描", "↻ Rescan"),
            t.accent_blue,
            FontStyle::UiSmall,
        );
        self.hit_regions.push((ref_btn, HitAction::TodoRescan));
        bx += 84;

        let all_btn = Rect::new(bx, tb.y + 3, 48, 22);
        canvas.fill_rounded_rect(
            all_btn,
            4,
            if self.todo_panel.filter_tag.is_none() {
                t.editor_selection_bg
            } else {
                t.window_bg
            },
        );
        canvas.draw_text_centered(all_btn, "ALL", t.text_primary, FontStyle::UiSmall);
        self.hit_regions
            .push((all_btn, HitAction::TodoSetFilter(None)));
        bx += 54;

        for tag in TodoTag::all() {
            let b = Rect::new(bx, tb.y + 3, 56, 22);
            let active = self.todo_panel.filter_tag == Some(*tag);
            canvas.fill_rounded_rect(
                b,
                4,
                if active {
                    t.editor_selection_bg
                } else {
                    t.window_bg
                },
            );
            canvas.draw_text_centered(b, tag.badge(), t.warning_yellow, FontStyle::UiSmall);
            self.hit_regions
                .push((b, HitAction::TodoSetFilter(Some(*tag))));
            bx += 62;
        }

        let mut y = tb.y + tb.h + 8;
        let items: Vec<TodoItem> = self
            .todo_panel
            .items
            .iter()
            .filter(|i| self.todo_panel.filter_tag.map_or(true, |ft| i.tag == ft))
            .cloned()
            .collect();
        if items.is_empty() {
            canvas.draw_text_styled(
                content_rect.x + 12,
                y,
                self.tr("当前工作区没有匹配的 TODO / FIXME 标记", "No matching TODO / FIXME items found"),
                t.text_muted,
                content_rect.w - 24,
                FontStyle::UiSmall,
            );
            return;
        }
        for item in items.iter().skip(self.todo_panel.scroll) {
            if y + 22 > content_rect.y + content_rect.h - 4 {
                break;
            }
            let row = Rect::new(content_rect.x + 8, y, content_rect.w - 16, 21);
            if row.contains(hx, hy) {
                canvas.fill_rounded_rect(row, 4, t.popup_hover_bg);
            }
            let col = match item.tag {
                TodoTag::Fixme | TodoTag::Bug => t.breakpoint_red,
                TodoTag::Hack => t.debug_orange,
                _ => t.warning_yellow,
            };
            canvas.draw_text_styled(row.x + 6, row.y + 3, item.tag.badge(), col, 52, FontStyle::UiBold);
            canvas.draw_text_ellipsis(
                row.x + 62,
                row.y + 3,
                &format!("{}:{}  {}", item.relative_path, item.line_0 + 1, item.text),
                t.text_primary,
                row.w - 70,
                FontStyle::CodeMono,
            );
            self.hit_regions.push((
                row,
                HitAction::OpenFileAtLine(item.path.clone(), Some(item.line_0 + 1)),
            ));
            y += 22;
        }
    }

    pub(crate) fn render_http_client_tool_window(
        &mut self,
        canvas: &mut SurfaceCanvas,
        content_rect: Rect,
    ) {
        self.sync_http_requests_from_active_file();
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let tb = Rect::new(content_rect.x + 6, content_rect.y + 4, content_rect.w - 12, 28);
        canvas.fill_rounded_rect(tb, 5, t.panel_bg);

        let send_btn = Rect::new(tb.x + 6, tb.y + 3, 108, 22);
        canvas.stroke_rounded_rect(send_btn, 4, t.run_green, t.window_bg);
        canvas.draw_text_centered(
            send_btn,
            if self.http_client.is_sending {
                self.tr("⏳ 请求中...", "⏳ Sending...")
            } else {
                self.tr("▶ 发送请求", "▶ Send Request")
            },
            t.run_green,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((send_btn, HitAction::HttpClientSendSelected));

        let sample_btn = Rect::new(tb.x + 122, tb.y + 3, 138, 22);
        canvas.stroke_rounded_rect(sample_btn, 4, t.border_color, t.window_bg);
        canvas.draw_text_centered(
            sample_btn,
            self.tr("+ 新建 requests.http", "+ New requests.http"),
            t.accent_blue,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((sample_btn, HitAction::HttpClientCreateSampleFile));

        let body_y = tb.y + tb.h + 6;
        let body_h = (content_rect.y + content_rect.h - body_y - 4).max(30);
        let left_w = ((content_rect.w * 36) / 100).clamp(160, 340);
        let left_rect = Rect::new(content_rect.x + 6, body_y, left_w, body_h);
        let right_rect = Rect::new(
            left_rect.x + left_w + 8,
            body_y,
            (content_rect.w - left_w - 20).max(80),
            body_h,
        );
        canvas.fill_rounded_rect(left_rect, 5, t.panel_bg);
        canvas.fill_rounded_rect(right_rect, 5, t.window_bg);

        let mut ry = left_rect.y + 6;
        if self.http_client.requests_in_file.is_empty() {
            canvas.draw_text_ellipsis(
                left_rect.x + 8,
                ry,
                self.tr("打开任意 .http 文件或点击「+ 新建 requests.http」", "Open a .http file or click + New requests.http"),
                t.text_muted,
                left_rect.w - 16,
                FontStyle::UiSmall,
            );
        } else {
            let reqs = self.http_client.requests_in_file.clone();
            for (idx, req) in reqs.iter().enumerate() {
                if ry + 24 > left_rect.y + left_rect.h - 4 {
                    break;
                }
                let row = Rect::new(left_rect.x + 4, ry, left_rect.w - 8, 22);
                let sel = idx == self.http_client.selected_request_idx;
                if sel {
                    canvas.fill_rounded_rect(row, 4, t.editor_selection_bg);
                } else if row.contains(hx, hy) {
                    canvas.fill_rounded_rect(row, 4, t.popup_hover_bg);
                }
                canvas.draw_text_ellipsis(
                    row.x + 6,
                    row.y + 3,
                    &format!("{}  {}", req.method, req.name),
                    if sel { 0xFFFFFF } else { t.run_green },
                    row.w - 12,
                    FontStyle::CodeMono,
                );
                self.hit_regions
                    .push((row, HitAction::HttpClientSelectRequest(idx)));
                ry += 24;
            }
        }

        let mut oy = right_rect.y + 6;
        if let Some(resp) = &self.http_client.last_response {
            let status_col = if resp.error.is_some() || resp.status_code >= 400 {
                t.breakpoint_red
            } else {
                t.run_green
            };
            canvas.draw_text_ellipsis(
                right_rect.x + 10,
                oy,
                &format!(
                    "[{}] {} {}  →  {} {}  ({} ms, {} B, {} hdrs)",
                    resp.request_name,
                    resp.method,
                    resp.url,
                    resp.status_code,
                    resp.status_text,
                    resp.duration_ms,
                    resp.size_bytes,
                    resp.headers.len()
                ),
                status_col,
                right_rect.w - 20,
                FontStyle::UiBold,
            );
            oy += 22;
            if let Some(err) = &resp.error {
                canvas.draw_text_ellipsis(
                    right_rect.x + 10,
                    oy,
                    err,
                    t.breakpoint_red,
                    right_rect.w - 20,
                    FontStyle::CodeMono,
                );
            } else {
                for line in resp.body.lines().skip(self.http_client.response_scroll) {
                    if oy + 18 > right_rect.y + right_rect.h - 4 {
                        break;
                    }
                    canvas.draw_text_ellipsis(
                        right_rect.x + 10,
                        oy,
                        line,
                        t.text_primary,
                        right_rect.w - 20,
                        FontStyle::CodeMono,
                    );
                    oy += 18;
                }
            }
        } else {
            canvas.draw_text_styled(
                right_rect.x + 10,
                oy,
                self.tr("响应结果与 JSON 格式化输出将显示在这里", "HTTP response status, headers & formatted JSON will appear here"),
                t.text_muted,
                right_rect.w - 20,
                FontStyle::UiSmall,
            );
        }
    }

    pub(crate) fn render_services_tool_window(
        &mut self,
        canvas: &mut SurfaceCanvas,
        content_rect: Rect,
    ) {
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let tb = Rect::new(content_rect.x + 6, content_rect.y + 4, content_rect.w - 12, 28);
        canvas.fill_rounded_rect(tb, 5, t.panel_bg);

        let docker_tab = Rect::new(tb.x + 6, tb.y + 3, 128, 22);
        let remote_tab = Rect::new(tb.x + 140, tb.y + 3, 160, 22);
        let refresh_btn = Rect::new(tb.x + 308, tb.y + 3, 76, 22);

        canvas.fill_rounded_rect(
            docker_tab,
            4,
            if self.services_remote.sub_tab == 0 {
                t.editor_selection_bg
            } else {
                t.window_bg
            },
        );
        canvas.draw_text_centered(
            docker_tab,
            "🐳 Docker & Compose",
            t.text_primary,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((docker_tab, HitAction::ServicesSelectSubTab(0)));

        canvas.fill_rounded_rect(
            remote_tab,
            4,
            if self.services_remote.sub_tab == 1 {
                t.editor_selection_bg
            } else {
                t.window_bg
            },
        );
        canvas.draw_text_centered(
            remote_tab,
            "🌐 SSH / WSL / DevContainer",
            t.text_primary,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((remote_tab, HitAction::ServicesSelectSubTab(1)));

        canvas.stroke_rounded_rect(refresh_btn, 4, t.border_color, t.window_bg);
        canvas.draw_text_centered(
            refresh_btn,
            if self.services_remote.is_loading {
                "⏳..."
            } else {
                self.tr("↻ 刷新", "↻ Refresh")
            },
            t.accent_blue,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((refresh_btn, HitAction::ServicesRefresh));

        canvas.draw_text_ellipsis(
            tb.x + 394,
            tb.y + 7,
            &self.services_remote.status_message,
            t.text_muted,
            (tb.w - 404).max(40),
            FontStyle::UiSmall,
        );

        let body_y = tb.y + tb.h + 6;
        let body_h = (content_rect.y + content_rect.h - body_y - 4).max(30);

        if self.services_remote.sub_tab == 0 {
            let left_w = ((content_rect.w * 52) / 100).clamp(220, 560);
            let left_rect = Rect::new(content_rect.x + 6, body_y, left_w, body_h);
            let right_rect = Rect::new(
                left_rect.x + left_w + 8,
                body_y,
                (content_rect.w - left_w - 20).max(80),
                body_h,
            );
            canvas.fill_rounded_rect(left_rect, 5, t.panel_bg);
            canvas.fill_rounded_rect(right_rect, 5, t.window_bg);

            let mut cy = left_rect.y + 6;
            if self.services_remote.containers.is_empty() {
                canvas.draw_text_ellipsis(
                    left_rect.x + 10,
                    cy,
                    self.tr("未检测到运行或已停止的 Docker 容器（点击刷新重新探测）", "No Docker containers detected (click Refresh to probe)"),
                    t.text_muted,
                    left_rect.w - 20,
                    FontStyle::UiSmall,
                );
            } else {
                let containers = self.services_remote.containers.clone();
                for c in &containers {
                    if cy + 26 > left_rect.y + left_rect.h - 4 {
                        break;
                    }
                    let row = Rect::new(left_rect.x + 4, cy, left_rect.w - 8, 24);
                    if row.contains(hx, hy) {
                        canvas.fill_rounded_rect(row, 4, t.popup_hover_bg);
                    }
                    let col = if c.running { t.run_green } else { t.text_muted };
                    canvas.draw_text_ellipsis(
                        row.x + 6,
                        row.y + 4,
                        &format!(
                            "{} {} ({}) — {} {}",
                            if c.running { "●" } else { "○" },
                            c.name,
                            c.image,
                            c.status,
                            c.ports
                        ),
                        col,
                        (row.w - 140).max(40),
                        FontStyle::CodeMono,
                    );
                    let act_btn = Rect::new(row.x + row.w - 126, row.y + 2, 58, 20);
                    let logs_btn = Rect::new(row.x + row.w - 64, row.y + 2, 58, 20);
                    canvas.stroke_rounded_rect(act_btn, 4, t.border_color, t.window_bg);
                    canvas.draw_text_centered(
                        act_btn,
                        if c.running { "Stop" } else { "Start" },
                        if c.running { t.breakpoint_red } else { t.run_green },
                        FontStyle::UiSmall,
                    );
                    self.hit_regions.push((
                        act_btn,
                        HitAction::DockerContainerAction(
                            if c.running { "stop" } else { "start" }.to_string(),
                            c.id.clone(),
                        ),
                    ));
                    canvas.stroke_rounded_rect(logs_btn, 4, t.border_color, t.window_bg);
                    canvas.draw_text_centered(logs_btn, "Logs", t.accent_blue, FontStyle::UiSmall);
                    self.hit_regions.push((
                        logs_btn,
                        HitAction::DockerContainerAction("logs".to_string(), c.id.clone()),
                    ));
                    cy += 26;
                }
            }

            let mut ly = right_rect.y + 6;
            for line in self.services_remote.logs_text.lines().take(24) {
                if ly + 18 > right_rect.y + right_rect.h - 4 {
                    break;
                }
                canvas.draw_text_ellipsis(
                    right_rect.x + 8,
                    ly,
                    line,
                    t.text_secondary,
                    right_rect.w - 16,
                    FontStyle::CodeMono,
                );
                ly += 18;
            }
        } else {
            let panel = Rect::new(content_rect.x + 6, body_y, content_rect.w - 12, body_h);
            canvas.fill_rounded_rect(panel, 5, t.panel_bg);
            let mut ry = panel.y + 8;
            let targets = self.services_remote.remote_targets.clone();
            if targets.is_empty() {
                canvas.draw_text_ellipsis(
                    panel.x + 12,
                    ry,
                    self.tr("未发现 WSL / ~/.ssh/config / .devcontainer 配置（点击刷新扫描）", "No WSL / ~/.ssh/config / .devcontainer targets found (click Refresh)"),
                    t.text_muted,
                    panel.w - 24,
                    FontStyle::UiSmall,
                );
            } else {
                for (idx, rt) in targets.iter().enumerate() {
                    if ry + 28 > panel.y + panel.h - 4 {
                        break;
                    }
                    let row = Rect::new(panel.x + 6, ry, panel.w - 12, 26);
                    if row.contains(hx, hy) {
                        canvas.fill_rounded_rect(row, 4, t.popup_hover_bg);
                    }
                    canvas.draw_text_ellipsis(
                        row.x + 8,
                        row.y + 5,
                        &format!("[{}]  {}   ({})", rt.kind, rt.name, rt.detail),
                        t.text_primary,
                        (row.w - 140).max(60),
                        FontStyle::CodeMono,
                    );
                    let shell_btn = Rect::new(row.x + row.w - 124, row.y + 3, 116, 20);
                    canvas.stroke_rounded_rect(shell_btn, 4, t.accent_blue, t.window_bg);
                    canvas.draw_text_centered(
                        shell_btn,
                        self.tr("打开远程终端", "Open Shell"),
                        t.accent_blue,
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((shell_btn, HitAction::RemoteOpenShell(idx)));
                    ry += 28;
                }
            }
        }
    }

    // ========================================================================
    // RENDERERS: Modals (Local History, 3-Way Merge, Replace in Files) & Plugins Settings
    // ========================================================================

    pub(crate) fn render_local_history_modal(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
        win_h: i32,
    ) {
        let Some(modal) = self.local_history_modal.clone() else {
            return;
        };
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        canvas.fill_rect_alpha(Rect::new(0, 0, win_w, win_h), 0x000000, 128);
        let mw = (win_w - 120).clamp(520, 880);
        let mh = (win_h - 120).clamp(360, 620);
        let rect = Rect::new((win_w - mw) / 2, (win_h - mh) / 2, mw, mh);
        self.active_overlay_rects.push(rect);
        canvas.fill_rounded_rect(rect, 10, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 10, t.border_color, t.popup_bg);

        canvas.draw_text_ellipsis(
            rect.x + 16,
            rect.y + 14,
            &format!(
                "{} — {}",
                self.tr("本地历史 Local History", "Local History"),
                modal.path.display()
            ),
            t.text_primary,
            mw - 120,
            FontStyle::UiBold,
        );

        let restore_btn = Rect::new(rect.x + mw - 180, rect.y + 10, 110, 26);
        let close_btn = Rect::new(rect.x + mw - 62, rect.y + 10, 48, 26);
        canvas.fill_rounded_rect(restore_btn, 5, t.accent_blue);
        canvas.draw_text_centered(
            restore_btn,
            self.tr("恢复此版本", "Restore"),
            0xFFFFFF,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((restore_btn, HitAction::LocalHistoryRestore));

        canvas.stroke_rounded_rect(close_btn, 5, t.border_color, t.panel_bg);
        canvas.draw_text_centered(close_btn, "Esc", t.text_secondary, FontStyle::UiSmall);
        self.hit_regions
            .push((close_btn, HitAction::CloseModalOrPopup));

        let left = Rect::new(rect.x + 12, rect.y + 46, 240, mh - 58);
        let right = Rect::new(left.x + left.w + 10, rect.y + 46, mw - left.w - 34, mh - 58);
        canvas.fill_rounded_rect(left, 6, t.panel_bg);
        canvas.fill_rounded_rect(right, 6, t.editor_bg);

        let mut y = left.y + 8;
        for (idx, e) in modal.entries.iter().enumerate() {
            if y + 32 > left.y + left.h - 4 {
                break;
            }
            let r = Rect::new(left.x + 6, y, left.w - 12, 30);
            let sel = idx == modal.selected_idx;
            if sel {
                canvas.fill_rounded_rect(r, 5, t.editor_selection_bg);
            } else if r.contains(hx, hy) {
                canvas.fill_rounded_rect(r, 5, t.popup_hover_bg);
            }
            canvas.draw_text_ellipsis(
                r.x + 8,
                r.y + 4,
                &e.label,
                if sel { 0xFFFFFF } else { t.text_primary },
                r.w - 16,
                FontStyle::UiSmall,
            );
            canvas.draw_text_ellipsis(
                r.x + 8,
                r.y + 16,
                &format!("{} lines  •  ts:{}", e.line_count, e.timestamp_secs),
                t.text_muted,
                r.w - 16,
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((r, HitAction::LocalHistorySelect(idx)));
            y += 34;
        }

        if let Some(sel_entry) = modal.entries.get(modal.selected_idx) {
            let mut py = right.y + 8;
            for (i, line) in sel_entry.content.lines().enumerate() {
                if py + 18 > right.y + right.h - 4 {
                    break;
                }
                canvas.draw_text_ellipsis(
                    right.x + 8,
                    py,
                    &format!("{:>4}  {}", i + 1, line),
                    t.text_primary,
                    right.w - 16,
                    FontStyle::CodeMono,
                );
                py += 18;
            }
        }
    }

    pub(crate) fn render_three_way_merge_modal(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
        win_h: i32,
    ) {
        let Some(modal) = self.three_way_merge_modal.clone() else {
            return;
        };
        let t = self.theme;
        canvas.fill_rect_alpha(Rect::new(0, 0, win_w, win_h), 0x000000, 140);
        let mw = (win_w - 60).clamp(640, 1280);
        let mh = (win_h - 80).clamp(420, 780);
        let rect = Rect::new((win_w - mw) / 2, (win_h - mh) / 2, mw, mh);
        self.active_overlay_rects.push(rect);
        canvas.fill_rounded_rect(rect, 10, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 10, t.accent_blue, t.popup_bg);

        canvas.draw_text_ellipsis(
            rect.x + 14,
            rect.y + 12,
            &format!(
                "3-Way Merge: {}  —  {}",
                modal.merge.relative_path.display(),
                modal.status_msg
            ),
            t.text_primary,
            mw - 420,
            FontStyle::UiBold,
        );

        let mut bx = rect.x + mw - 404;
        for (lbl, bw, act, col) in [
            ("Accept All Left", 104, HitAction::MergeAcceptAll(0), t.accent_blue),
            ("Accept All Right", 108, HitAction::MergeAcceptAll(1), t.syn_function),
            ("Apply & Stage", 112, HitAction::MergeApplyAndStage, t.run_green),
            ("Esc", 52, HitAction::CloseModalOrPopup, t.text_muted),
        ] {
            let b = Rect::new(bx, rect.y + 8, bw, 26);
            canvas.stroke_rounded_rect(b, 5, col, t.panel_bg);
            canvas.draw_text_centered(b, lbl, col, FontStyle::UiSmall);
            self.hit_regions.push((b, act));
            bx += bw + 6;
        }

        // Hunk quick bar
        let hunk_bar = Rect::new(rect.x + 12, rect.y + 42, mw - 24, 30);
        canvas.fill_rounded_rect(hunk_bar, 5, t.panel_bg);
        let mut hx_btn = hunk_bar.x + 8;
        for (idx, h) in modal.merge.hunks.iter().take(6).enumerate() {
            let state_col = match h.resolution {
                ConflictResolution::Unresolved => t.breakpoint_red,
                _ => t.run_green,
            };
            let b = Rect::new(hx_btn, hunk_bar.y + 4, 96, 22);
            canvas.fill_rounded_rect(
                b,
                4,
                if idx == modal.selected_hunk {
                    t.editor_selection_bg
                } else {
                    t.window_bg
                },
            );
            canvas.draw_text_centered(
                b,
                &format!("Hunk #{} {:?}", idx + 1, h.resolution),
                state_col,
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((b, HitAction::MergeSelectHunk(idx)));
            hx_btn += 102;
        }

        if let Some(sel_h) = modal.merge.hunks.get(modal.selected_hunk) {
            let ax = hunk_bar.x + hunk_bar.w - 266;
            for (i, (lbl, mode)) in [("Left", 0u8), ("Both", 2u8), ("Right", 1u8)]
                .into_iter()
                .enumerate()
            {
                let b = Rect::new(ax + (i as i32) * 86, hunk_bar.y + 4, 80, 22);
                canvas.stroke_rounded_rect(b, 4, t.accent_blue, t.window_bg);
                canvas.draw_text_centered(b, &format!("Use {lbl}"), t.text_primary, FontStyle::UiSmall);
                self.hit_regions
                    .push((b, HitAction::MergeResolveHunk(sel_h.id, mode)));
            }
        }

        // 三栏内容: Local (Ours) | Result (Merged) | Remote (Theirs)
        let cols_y = hunk_bar.y + hunk_bar.h + 8;
        let cols_h = (rect.y + rect.h - cols_y - 12).max(120);
        let col_w = (mw - 40) / 3;
        let merged_out = modal.merge.build_merged_output();
        let panes = [
            ("Local (Ours)", modal.merge.ours_text.as_str(), t.accent_blue),
            ("Merged Result", merged_out.as_str(), t.run_green),
            ("Remote (Theirs)", modal.merge.theirs_text.as_str(), t.syn_function),
        ];
        for (i, (title, body, col)) in panes.into_iter().enumerate() {
            let pr = Rect::new(rect.x + 12 + (i as i32) * (col_w + 8), cols_y, col_w, cols_h);
            canvas.fill_rounded_rect(pr, 6, t.editor_bg);
            canvas.stroke_rounded_rect(pr, 6, t.border_color, t.editor_bg);
            canvas.draw_text_styled(pr.x + 8, pr.y + 6, title, col, pr.w - 16, FontStyle::UiBold);
            let mut ly = pr.y + 28;
            for (ln, line) in body.lines().skip(modal.scroll_line).enumerate() {
                if ly + 18 > pr.y + pr.h - 4 {
                    break;
                }
                let lcol = if line.starts_with("<<<<<<<")
                    || line.starts_with("=======")
                    || line.starts_with(">>>>>>>")
                {
                    t.breakpoint_red
                } else {
                    t.text_primary
                };
                canvas.draw_text_ellipsis(
                    pr.x + 8,
                    ly,
                    &format!("{:>3} {}", ln + 1 + modal.scroll_line, line),
                    lcol,
                    pr.w - 16,
                    FontStyle::CodeMono,
                );
                ly += 18;
            }
        }
    }

    pub(crate) fn render_replace_in_files_modal(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
        win_h: i32,
    ) {
        let t = self.theme;
        canvas.fill_rect_alpha(Rect::new(0, 0, win_w, win_h), 0x000000, 128);
        let mw = 560.min((win_w - 40).max(320));
        let mh = 320;
        let rect = Rect::new((win_w - mw) / 2, (win_h - mh) / 2, mw, mh);
        self.active_overlay_rects.push(rect);
        canvas.fill_rounded_rect(rect, 10, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 10, t.accent_blue, t.popup_bg);

        canvas.draw_text_styled(
            rect.x + 16,
            rect.y + 14,
            self.tr("在文件中替换 Replace in Files (Ctrl+Shift+R)", "Replace in Files (Ctrl+Shift+R)"),
            t.text_primary,
            mw - 80,
            FontStyle::UiBold,
        );

        let fields = [
            (0u8, self.tr("查找内容", "Find"), self.replace_in_files_modal.find_input.as_str().to_string()),
            (1u8, self.tr("替换为", "Replace"), self.replace_in_files_modal.replace_input.as_str().to_string()),
            (2u8, self.tr("文件过滤 (如 *.rs, *.vue)", "File Mask (e.g. *.rs, *.vue)"), self.replace_in_files_modal.glob_input.as_str().to_string()),
        ];
        let mut y = rect.y + 46;
        for (fid, label, val) in fields {
            canvas.draw_text_styled(rect.x + 16, y, label, t.text_secondary, mw - 32, FontStyle::UiSmall);
            let box_r = Rect::new(rect.x + 16, y + 18, mw - 32, 28);
            let active = self.replace_in_files_modal.active_field == fid;
            canvas.stroke_rounded_rect(
                box_r,
                5,
                if active { t.accent_blue } else { t.border_color },
                t.editor_bg,
            );
            canvas.draw_text_ellipsis(
                box_r.x + 8,
                box_r.y + 6,
                if val.is_empty() { "..." } else { &val },
                if val.is_empty() { t.text_muted } else { t.text_primary },
                box_r.w - 16,
                FontStyle::CodeMono,
            );
            self.hit_regions
                .push((box_r, HitAction::ReplaceInFilesFocusField(fid)));
            y += 54;
        }

        // Option toggles
        let mut ox = rect.x + 16;
        for (lbl, on, opt_id) in [
            ("Aa Case", self.replace_in_files_modal.case_sensitive, 0u8),
            (".* Regex", self.replace_in_files_modal.use_regex, 1u8),
            ("\\b Word", self.replace_in_files_modal.whole_word, 2u8),
        ] {
            let b = Rect::new(ox, y + 4, 84, 24);
            canvas.fill_rounded_rect(
                b,
                4,
                if on { t.editor_selection_bg } else { t.panel_bg },
            );
            canvas.draw_text_centered(
                b,
                lbl,
                if on { 0xFFFFFF } else { t.text_secondary },
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((b, HitAction::ReplaceInFilesToggleOption(opt_id)));
            ox += 92;
        }

        let prev_btn = Rect::new(rect.x + mw - 270, y + 4, 118, 26);
        let apply_btn = Rect::new(rect.x + mw - 144, y + 4, 128, 26);
        canvas.stroke_rounded_rect(prev_btn, 5, t.accent_blue, t.panel_bg);
        canvas.draw_text_centered(
            prev_btn,
            self.tr("预览匹配", "Preview"),
            t.accent_blue,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((prev_btn, HitAction::ReplaceInFilesRun(true)));

        canvas.fill_rounded_rect(apply_btn, 5, t.accent_blue);
        canvas.draw_text_centered(
            apply_btn,
            self.tr("全部替换", "Replace All"),
            0xFFFFFF,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((apply_btn, HitAction::ReplaceInFilesRun(false)));

        canvas.draw_text_ellipsis(
            rect.x + 16,
            y + 42,
            &self.replace_in_files_modal.status_msg,
            t.run_green,
            mw - 32,
            FontStyle::UiSmall,
        );
    }

    pub(crate) fn render_settings_plugins_upgraded(
        &mut self,
        canvas: &mut SurfaceCanvas,
        flow: &mut SettingsFlow,
        x: i32,
        w: i32,
    ) {
        let t = self.theme;
        let intro = self.tr(
            "管理内置扩展包、用户自定义插件（主题 / 快捷键 / LSP / DAP / MCP），支持热重载。",
            "Manage bundled packs & user extensions (Themes / Keymaps / LSP / DAP / MCP) with hot reload.",
        );
        self.settings_note(canvas, flow, x, w, intro);

        if let Some(y) = flow.place(32, 8) {
            let reload_btn = Rect::new(x, y, 130, 26);
            let sample_btn = Rect::new(x + 138, y, 186, 26);
            canvas.stroke_rounded_rect(reload_btn, 5, t.accent_blue, t.editor_bg);
            canvas.draw_text_centered(
                reload_btn,
                self.tr("↻ 重新加载插件", "↻ Reload Plugins"),
                t.accent_blue,
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((reload_btn, HitAction::PluginsReload));

            canvas.stroke_rounded_rect(sample_btn, 5, t.run_green, t.editor_bg);
            canvas.draw_text_centered(
                sample_btn,
                self.tr("+ 生成示例扩展插件", "+ Scaffold Sample Plugin"),
                t.run_green,
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((sample_btn, HitAction::PluginsScaffoldSample));
        }

        let sec = self.tr("已发现的插件与扩展", "Discovered Plugins & Extensions");
        self.settings_section(canvas, flow, x, w, sec);
        let plugins = self.plugin_registry.plugins.clone();
        for p in &plugins {
            if let Some(y) = flow.place(44, 6) {
                let card = Rect::new(x, y, w, 40);
                canvas.fill_rounded_rect(card, 6, t.editor_bg);
                canvas.stroke_rounded_rect(card, 6, t.border_color, t.editor_bg);
                canvas.draw_text_ellipsis(
                    card.x + 10,
                    card.y + 5,
                    &format!("{}  v{}  [{}]", p.name, p.version, p.category),
                    t.text_primary,
                    w - 110,
                    FontStyle::UiBold,
                );
                canvas.draw_text_ellipsis(
                    card.x + 10,
                    card.y + 22,
                    &p.description,
                    t.text_muted,
                    w - 110,
                    FontStyle::UiSmall,
                );
                let toggle = Rect::new(card.x + w - 82, card.y + 8, 72, 24);
                canvas.fill_rounded_rect(
                    toggle,
                    5,
                    if p.enabled { t.run_green } else { t.panel_bg },
                );
                canvas.draw_text_centered(
                    toggle,
                    if p.enabled {
                        self.tr("已启用", "Enabled")
                    } else {
                        self.tr("已禁用", "Disabled")
                    },
                    if p.enabled { 0xFFFFFF } else { t.text_muted },
                    FontStyle::UiSmall,
                );
                self.hit_regions
                    .push((toggle, HitAction::PluginsToggle(p.id.clone())));
            }
        }

        let custom_themes: Vec<(String, String)> = self
            .plugin_registry
            .custom_themes()
            .into_iter()
            .map(|th| (th.id.clone(), th.name.clone()))
            .collect();
        if !custom_themes.is_empty() {
            let tsec = self.tr("插件自定义主题", "Plugin Custom Themes");
            self.settings_section(canvas, flow, x, w, tsec);
            for (tid, tname) in custom_themes {
                if let Some(y) = flow.place(30, 6) {
                    let b = Rect::new(x, y, 220, 26);
                    let active = self.plugin_registry.active_custom_theme_id.as_deref() == Some(&tid);
                    canvas.stroke_rounded_rect(
                        b,
                        5,
                        if active { t.accent_blue } else { t.border_color },
                        t.editor_bg,
                    );
                    canvas.draw_text_centered(
                        b,
                        &format!("🎨 {tname}"),
                        if active { t.accent_blue } else { t.text_primary },
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((b, HitAction::PluginsApplyTheme(tid)));
                }
            }
        }
    }

    pub fn scaffold_and_reload_sample_plugin(&mut self) {
        let dir = self
            .persistence_dir
            .clone()
            .or_else(crate::persistence::default_storage_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("plugins");
        match PluginRegistry::scaffold_sample_plugin(&dir) {
            Ok(p) => {
                if !self.plugin_registry.search_dirs.contains(&dir) {
                    self.plugin_registry.search_dirs.push(dir);
                }
                self.plugin_registry.reload();
                self.status_notification = format!(
                    "{}: {}",
                    self.tr("已生成并加载示例插件", "Scaffolded & loaded sample plugin"),
                    p.display()
                );
            }
            Err(err) => {
                self.status_notification = format!("Plugin scaffold failed: {err}");
            }
        }
    }
}

/// 辅助创建示例 `.http` 文件内容
pub fn sample_http_file_template() -> &'static str {
    "@host = https://httpbin.org\n\n### Health GET\nGET {{host}}/get\nAccept: application/json\n\n### Create Item POST\nPOST {{host}}/post\nContent-Type: application/json\n\n{\n  \"ide\": \"rust-ai-ide\",\n  \"mode\": \"all-in-one\"\n}\n"
}

pub fn http_request_lines_for_buffer(buf: &TextBuffer) -> Vec<HttpRequestSpec> {
    let ext = buf
        .path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "http" || ext == "rest" {
        parse_http_file(&buf.text())
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::SurfaceCanvas;
    use crate::test_runner::TestCaseRecord;
    use ide_core::{IdeAction, ToolWindowId};
    use ide_git::ThreeWayMergeState;

    fn make_temp_workspace(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "rust_ai_ide_all_in_one_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"sample_ide_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/main.rs"),
            "fn compute_score(base: i32, bonus: i32) -> i32 {\n    let total = base + bonus;\n    // TODO: optimize scoring formula\n    total\n}\n\nfn main() {\n    let value = compute_score(10, 5);\n    let text = String::from(\"ok\");\n    println!(\"{} {}\", value, text);\n}\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn all_in_one_p0_completion_signature_quickfix_and_cross_file_rename() {
        let root = make_temp_workspace("p0");
        let mut state = IdeApplicationState::new(root.clone());
        let main_rs = root.join("src/main.rs");
        state.open_file(main_rs.clone());
        let mut canvas = SurfaceCanvas::new(1440, 900);

        // 1. Trigger Signature Help inside compute_score(10, 5)
        state.active_buffer_mut().set_cursor(7, 32, false);
        state.execute_ide_action(IdeAction::TriggerSignatureHelp);
        assert!(state.signature_help_popup.is_some());
        state.render(&mut canvas);
        state.signature_help_popup = None;

        // 2. Trigger IntelliSense Completion & accept
        state.active_buffer_mut().set_cursor(7, 20, false);
        state.execute_ide_action(IdeAction::TriggerCompletion);
        assert!(state.completion_popup.is_some());
        state.render(&mut canvas);
        assert!(state.accept_active_completion());
        state.active_buffer_mut().undo();

        // 3. Trigger Code Actions / Quick Fix popup (Alt+Enter)
        state.active_buffer_mut().set_cursor(2, 6, false);
        state.execute_ide_action(IdeAction::ShowIntentionActions);
        assert!(state.code_actions_popup.is_some());
        assert!(!state.code_actions_popup.as_ref().unwrap().actions.is_empty());
        state.render(&mut canvas);
        state.code_actions_popup = None;

        // 4. Semantic Rename across buffers
        state.rename_symbol_target = Some("compute_score".to_string());
        state.modal_text_input.set_text("calculate_score");
        state.submit_rename_symbol();
        assert!(state.active_buffer().text().contains("fn calculate_score"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn all_in_one_p1_split_multicursor_folding_history_tests_and_3way_merge() {
        let root = make_temp_workspace("p1");
        let mut state = IdeApplicationState::new(root.clone());
        state.open_file(root.join("src/main.rs"));
        let mut canvas = SurfaceCanvas::new(1440, 900);

        // 1. Multi-cursor Alt+J
        state.active_buffer_mut().set_cursor(1, 9, false); // on "total"
        state.execute_ide_action(IdeAction::AddNextOccurrence);
        state.execute_ide_action(IdeAction::AddNextOccurrence);
        assert!(state.active_buffer().has_multi_cursors());

        // 2. Code Folding & Sticky Scroll & Inlay Hints
        state.execute_ide_action(IdeAction::ToggleCodeFold);
        state.scroll_line = 2;
        state.render(&mut canvas);
        state.execute_ide_action(IdeAction::UnfoldAll);

        // 3. Split Editor Right & Down
        state.execute_ide_action(IdeAction::SplitEditorRight);
        assert_eq!(state.split_orientation, SplitOrientation::Right);
        state.render(&mut canvas);
        state.execute_ide_action(IdeAction::SplitEditorDown);
        assert_eq!(state.split_orientation, SplitOrientation::Down);
        state.render(&mut canvas);
        state.execute_ide_action(IdeAction::CloseSplitEditor);

        // 4. Local History snapshot & modal render
        state.execute_ide_action(IdeAction::SaveActiveFile);
        state.execute_ide_action(IdeAction::ShowLocalHistory);
        assert_eq!(state.focus, FocusTarget::LocalHistoryModal);
        state.render(&mut canvas);
        state.focus = FocusTarget::Editor;
        state.local_history_modal = None;

        // 5. Interactive Test Runner tool window
        state.test_runner.inject_synthetic_results(vec![
            TestCaseRecord {
                id: "auth::login_ok".to_string(),
                suite: "auth".to_string(),
                name: "login_ok".to_string(),
                status: TestCaseStatus::Passed,
                duration_ms: Some(12),
                output_lines: vec!["ok".to_string()],
                failure_location: None,
            },
            TestCaseRecord {
                id: "auth::token_expired".to_string(),
                suite: "auth".to_string(),
                name: "token_expired".to_string(),
                status: TestCaseStatus::Failed,
                duration_ms: Some(19),
                output_lines: vec!["assertion failed".to_string()],
                failure_location: Some((root.join("src/main.rs"), 6)),
            },
        ]);
        state.bottom_tool = Some(ToolWindowId::Tests);
        state.render(&mut canvas);

        // 6. 3-Way Git Merge modal render & hunk resolution
        let conflict_text = "<<<<<<< HEAD\nlet x = 1;\n=======\nlet x = 2;\n>>>>>>> feat\n";
        let hunks = ide_git::parse_conflict_markers(conflict_text);
        assert_eq!(hunks.len(), 1);
        state.three_way_merge_modal = Some(ThreeWayMergeModalState {
            merge: ThreeWayMergeState {
                relative_path: PathBuf::from("src/main.rs"),
                full_path: root.join("src/main.rs"),
                base_text: "let x = 0;\n".to_string(),
                ours_text: "let x = 1;\n".to_string(),
                theirs_text: "let x = 2;\n".to_string(),
                working_text: conflict_text.to_string(),
                hunks,
            },
            selected_hunk: 0,
            scroll_line: 0,
            status_msg: "1 conflict".to_string(),
        });
        state.focus = FocusTarget::ThreeWayMergeModal;
        state.render(&mut canvas);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn all_in_one_p2_plugins_http_db_services_bookmarks_todo_and_replace_render_cleanly() {
        let root = make_temp_workspace("p2");
        let mut state = IdeApplicationState::new(root.clone());
        state.open_file(root.join("src/main.rs"));
        let mut canvas = SurfaceCanvas::new(1440, 900);

        // 1. Bookmarks
        state.execute_ide_action(IdeAction::ToggleBookmark);
        assert_eq!(state.bookmarks.len(), 1);
        state.left_tool = Some(ToolWindowId::Bookmarks);
        state.render(&mut canvas);

        // 2. TODO Scanner
        state.execute_ide_action(IdeAction::ToggleTodoWindow);
        assert!(!state.todo_panel.items.is_empty());
        state.render(&mut canvas);

        // 3. HTTP Client tool window + .http parsing
        let http_path = root.join("requests.http");
        fs::write(&http_path, sample_http_file_template()).unwrap();
        state.open_file(http_path);
        state.bottom_tool = Some(ToolWindowId::HttpClient);
        state.render(&mut canvas);
        assert_eq!(state.http_client.requests_in_file.len(), 2);

        // 4. Database Explorer tool window (all 3 tabs + modals + .db open_file integration)
        let db_file = root.join("local.sqlite");
        fs::write(&db_file, b"SQLite format 3\0").unwrap();
        fs::write(
            root.join(".env"),
            "DATABASE_URL=postgresql://user:pass@localhost:5432/appdb\n",
        )
        .unwrap();
        state.db_explorer.discover_workspace_databases(&root);
        assert!(state
            .db_explorer
            .profiles
            .iter()
            .any(|p| p.kind == crate::ide_tools::DbEngineKind::Postgres));
        state.open_file(db_file);
        assert_eq!(state.bottom_tool, Some(ToolWindowId::Database));
        state.db_explorer.tables = vec![crate::db_explorer::DbTableEntry {
            name: "users".to_string(),
            kind: crate::ide_tools::DbObjectKind::Table,
            meta_hint: "TABLE".to_string(),
        }];
        state.db_explorer.active_table = Some("users".to_string());
        state.db_explorer.last_result = Some(crate::db_explorer::DbQueryResult {
            columns: vec!["id".to_string(), "name".to_string()],
            rows: vec![vec!["1".to_string(), "Alice".to_string()]],
            null_cells: vec![vec![false, false]],
            status_message: "1 row".to_string(),
            ..Default::default()
        });
        state.render(&mut canvas);
        state.db_explorer.right_tab = crate::ide_tools::DbRightViewTab::Structure;
        state.render(&mut canvas);
        state.db_explorer.right_tab = crate::ide_tools::DbRightViewTab::SqlConsole;
        state.render(&mut canvas);
        state.db_explorer.modal = Some(crate::ide_tools::DbModalState::new_table());
        state.focus = FocusTarget::DatabaseModal;
        state.render(&mut canvas);
        state.db_explorer.modal = None;
        state.focus = FocusTarget::Editor;

        // 5. Docker Services & Remote tool window
        state.bottom_tool = Some(ToolWindowId::Services);
        state.render(&mut canvas);
        state.services_remote.sub_tab = 1;
        state.render(&mut canvas);

        // 6. Replace in Files modal (dry-run & apply)
        state.open_replace_in_files_modal();
        state.replace_in_files_modal.find_input.set_text("compute_score");
        state.replace_in_files_modal.replace_input.set_text("eval_score");
        state.run_replace_in_files(true);
        assert!(state.replace_in_files_modal.preview_summary.is_some());
        state.render(&mut canvas);
        state.run_replace_in_files(false);
        assert!(fs::read_to_string(root.join("src/main.rs"))
            .unwrap()
            .contains("eval_score"));

        // 7. Settings -> Plugins page
        state.execute_ide_action(IdeAction::OpenPluginsSettings);
        state.render(&mut canvas);
        assert!(!state.plugin_registry.plugins.is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
