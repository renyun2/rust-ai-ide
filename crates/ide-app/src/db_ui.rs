use crate::canvas::{FontStyle, Rect, SurfaceCanvas};
use crate::db_explorer::DbDiscoverySource;
use crate::ide_state::{FocusTarget, HitAction, IdeApplicationState};
use crate::ide_tools::{
    build_create_table_sql, DbEngineKind, DbModalKind, DbObjectKind, DbRightViewTab,
};

fn blend_rgb(bg: u32, fg: u32, alpha: f32) -> u32 {
    let a = alpha.clamp(0.0, 1.0);
    let r = (((bg >> 16) & 0xFF) as f32 * (1.0 - a) + ((fg >> 16) & 0xFF) as f32 * a) as u32;
    let g = (((bg >> 8) & 0xFF) as f32 * (1.0 - a) + ((fg >> 8) & 0xFF) as f32 * a) as u32;
    let b = ((bg & 0xFF) as f32 * (1.0 - a) + (fg & 0xFF) as f32 * a) as u32;
    (r << 16) | (g << 8) | b
}

impl IdeApplicationState {
    pub(crate) fn submit_database_modal(&mut self) {
        let Some(modal) = self.db_explorer.modal.clone() else {
            return;
        };
        let wakeup = self.wakeup_handle();
        match modal.kind {
            DbModalKind::Connection { edit_idx } => {
                self.db_explorer.save_connection_modal(
                    edit_idx,
                    modal.conn_kind,
                    modal.conn_name.as_str().to_string(),
                    modal.conn_target.as_str().to_string(),
                    modal.conn_docker.as_str().to_string(),
                    wakeup,
                );
                if self.db_explorer.modal.is_none() {
                    self.save_workspace_state();
                    self.focus = FocusTarget::Editor;
                }
            }
            DbModalKind::AddRow => {
                self.db_explorer.submit_add_row_modal(wakeup);
                self.focus = FocusTarget::Editor;
            }
            DbModalKind::NewTable => {
                self.db_explorer.submit_new_table_modal(wakeup);
                if self.db_explorer.modal.is_none() {
                    self.focus = FocusTarget::Editor;
                }
            }
            DbModalKind::AddColumn => {
                self.db_explorer.submit_add_column_modal(wakeup);
                if self.db_explorer.modal.is_none() {
                    self.focus = FocusTarget::Editor;
                }
            }
            DbModalKind::ConfirmDropTable(tbl) => {
                self.db_explorer.drop_table_confirmed(&tbl, wakeup);
                self.focus = FocusTarget::Editor;
            }
            DbModalKind::ConfirmTruncateTable(tbl) => {
                self.db_explorer.truncate_table_confirmed(&tbl, wakeup);
                self.focus = FocusTarget::Editor;
            }
            DbModalKind::ConfirmDeleteRow(row_idx) => {
                self.db_explorer.delete_row_confirmed(row_idx, wakeup);
                self.focus = FocusTarget::Editor;
            }
        }
    }

    pub(crate) fn render_database_tool_window(
        &mut self,
        canvas: &mut SurfaceCanvas,
        content_rect: Rect,
    ) {
        if self.db_explorer.profiles.is_empty() {
            self.db_explorer
                .discover_workspace_databases(&self.workspace_root);
        }
        if !self.db_explorer.runtime_discovered {
            self.db_explorer
                .discover_runtime_databases_async(self.wakeup_handle());
        }
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let caret_vis = self.caret_visible;

        // 1. Top Toolbar: Discovered Datasources + Connection Actions
        let tb = Rect::new(
            content_rect.x + 6,
            content_rect.y + 4,
            (content_rect.w - 12).max(120),
            30,
        );
        canvas.fill_rounded_rect(tb, 6, t.panel_bg);

        let mut bx = tb.x + 6;
        let add_conn_btn = Rect::new(bx, tb.y + 4, 24, 22);
        canvas.fill_rounded_rect(
            add_conn_btn,
            4,
            if add_conn_btn.contains(hx, hy) {
                t.popup_hover_bg
            } else {
                t.window_bg
            },
        );
        canvas.draw_text_centered(add_conn_btn, "+", t.accent_blue, FontStyle::UiBold);
        self.hit_regions
            .push((add_conn_btn, HitAction::DatabaseOpenAddConnection));
        bx += 28;

        let right_controls_w = 312;
        let overflow_btn_w = 64;
        let profiles_max_x = (tb.x + tb.w - right_controls_w - overflow_btn_w).max(bx + 120);
        let profiles = self.db_explorer.profiles.clone();
        let mut hidden_count = 0usize;
        for (idx, p) in profiles.iter().enumerate() {
            let prefix = match p.source {
                DbDiscoverySource::DockerContainer | DbDiscoverySource::PodmanContainer => {
                    if p.runtime_running == Some(false) {
                        "○ "
                    } else {
                        "🐳 "
                    }
                }
                DbDiscoverySource::LocalService => "● ",
                _ => "",
            };
            let label = format!("{prefix}{} · {}", p.name, p.source.badge());
            let (tw, _) = canvas.measure_text(&label, FontStyle::UiSmall);
            let w_btn = (tw + 18).clamp(84, 200);
            if bx + w_btn > profiles_max_x {
                hidden_count = profiles.len().saturating_sub(idx);
                break;
            }
            let b = Rect::new(bx, tb.y + 4, w_btn, 22);
            let sel = idx == self.db_explorer.active_profile_idx;
            canvas.fill_rounded_rect(
                b,
                4,
                if sel {
                    t.editor_selection_bg
                } else if b.contains(hx, hy) {
                    t.popup_hover_bg
                } else {
                    t.window_bg
                },
            );
            canvas.draw_text_ellipsis(
                b.x + 7,
                b.y + 4,
                &label,
                if sel {
                    0xFFFFFF
                } else if matches!(
                    p.source,
                    DbDiscoverySource::DockerContainer | DbDiscoverySource::PodmanContainer
                ) && p.runtime_running == Some(true)
                {
                    t.accent_blue
                } else {
                    t.text_secondary
                },
                w_btn - 14,
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((b, HitAction::DatabaseSelectProfile(idx)));
            bx += w_btn + 5;
        }

        if hidden_count > 0 || profiles.len() > 1 {
            let sw_lbl = if hidden_count > 0 {
                format!("+{hidden_count} ▾")
            } else {
                format!("{} ▾", profiles.len())
            };
            let sw_btn = Rect::new(bx, tb.y + 4, 54, 22);
            if sw_btn.x + sw_btn.w <= tb.x + tb.w - right_controls_w {
                canvas.stroke_rounded_rect(
                    sw_btn,
                    4,
                    if self.db_explorer.show_profile_switcher {
                        t.accent_blue
                    } else {
                        t.border_color
                    },
                    if sw_btn.contains(hx, hy) {
                        t.popup_hover_bg
                    } else {
                        t.window_bg
                    },
                );
                canvas.draw_text_centered(sw_btn, &sw_lbl, t.text_primary, FontStyle::UiSmall);
                self.hit_regions
                    .push((sw_btn, HitAction::DatabaseToggleProfileSwitcher));
            }
        }

        // Right toolbar actions: Edit, Scan, Test, Refresh
        let mut rx = tb.x + tb.w - 6;
        let refresh_btn = Rect::new(rx - 68, tb.y + 4, 68, 22);
        rx -= 74;
        let test_btn = Rect::new(rx - 62, tb.y + 4, 62, 22);
        rx -= 68;
        let scan_btn = Rect::new(rx - 74, tb.y + 4, 74, 22);
        rx -= 80;
        let edit_btn = Rect::new(rx - 52, tb.y + 4, 52, 22);

        canvas.stroke_rounded_rect(refresh_btn, 4, t.border_color, t.window_bg);
        canvas.draw_text_centered(
            refresh_btn,
            if self.db_explorer.is_running {
                "⏳..."
            } else {
                self.tr("↻ 刷新", "↻ Sync")
            },
            t.accent_blue,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((refresh_btn, HitAction::DatabaseRefreshTables));

        canvas.stroke_rounded_rect(test_btn, 4, t.border_color, t.window_bg);
        canvas.draw_text_centered(
            test_btn,
            self.tr("⚡ 测试", "⚡ Test"),
            t.run_green,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((test_btn, HitAction::DatabaseTestConnection));

        canvas.stroke_rounded_rect(scan_btn, 4, t.border_color, t.window_bg);
        canvas.draw_text_centered(
            scan_btn,
            if self.db_explorer.is_discovering {
                "⏳ 扫描"
            } else {
                self.tr("🔍 扫描", "🔍 Scan")
            },
            t.warning_yellow,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((scan_btn, HitAction::DatabaseScanSources));

        canvas.stroke_rounded_rect(edit_btn, 4, t.border_color, t.window_bg);
        canvas.draw_text_centered(
            edit_btn,
            self.tr("编辑", "Edit"),
            t.text_secondary,
            FontStyle::UiSmall,
        );
        self.hit_regions.push((
            edit_btn,
            HitAction::DatabaseOpenEditConnection(self.db_explorer.active_profile_idx),
        ));

        // 2. Main Split Body: Left Schema Explorer Tree + Right Data/Structure/Console
        let body_y = tb.y + tb.h + 6;
        let body_h = (content_rect.y + content_rect.h - body_y - 4).max(60);
        let left_w = (content_rect.w / 4).clamp(190, 270);
        let left_rect = Rect::new(content_rect.x + 6, body_y, left_w, body_h);
        let right_rect = Rect::new(
            left_rect.x + left_w + 8,
            body_y,
            (content_rect.w - left_w - 20).max(120),
            body_h,
        );
        self.db_left_tree_rect = left_rect;
        canvas.fill_rounded_rect(left_rect, 6, t.panel_bg);
        canvas.fill_rounded_rect(right_rect, 6, t.window_bg);

        self.render_db_left_schema_tree(canvas, left_rect, hx, hy, caret_vis);
        self.render_db_right_workspace(canvas, right_rect, hx, hy, caret_vis);
    }

    fn render_db_left_schema_tree(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
        hx: i32,
        hy: i32,
        caret_vis: bool,
    ) {
        let t = self.theme;
        let mut y = rect.y + 6;

        // Active source detail subtitle (click to open Data Sources switcher)
        if let Some(prof) = self.db_explorer.active_profile() {
            let hdr_r = Rect::new(rect.x + 6, y - 1, rect.w - 12, 18);
            if hdr_r.contains(hx, hy) {
                canvas.fill_rounded_rect(hdr_r, 3, t.popup_hover_bg);
            }
            let info = format!(
                "{} · {}",
                prof.kind.short_badge(),
                if prof.source_detail.is_empty() {
                    &prof.target
                } else {
                    &prof.source_detail
                }
            );
            canvas.draw_text_ellipsis(
                rect.x + 8,
                y,
                &info,
                t.text_muted,
                rect.w - 28,
                FontStyle::UiSmall,
            );
            canvas.draw_text_styled(
                rect.x + rect.w - 18,
                y,
                "▾",
                t.text_muted,
                14,
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((hdr_r, HitAction::DatabaseToggleProfileSwitcher));
        }
        y += 18;

        // Filter box + "+ Table" button
        let new_tbl_w = 56;
        let search_r = Rect::new(rect.x + 6, y, (rect.w - new_tbl_w - 16).max(60), 22);
        let new_tbl_r = Rect::new(search_r.x + search_r.w + 4, y, new_tbl_w, 22);
        self.db_table_search_rect = search_r;
        let search_focused = self.focus == FocusTarget::DatabaseTableSearchInput;
        canvas.stroke_rounded_rect(
            search_r,
            4,
            if search_focused {
                t.accent_blue
            } else {
                t.border_color
            },
            t.editor_bg,
        );
        self.db_explorer.table_search_input.render_singleline(
            canvas,
            search_r,
            6,
            search_r.y + 3,
            self.tr("筛选表...", "Filter..."),
            search_focused,
            caret_vis,
            t.text_primary,
            t.text_muted,
            t.editor_selection_bg,
            t.accent_blue,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((search_r, HitAction::DatabaseFocusTableSearch));

        canvas.fill_rounded_rect(
            new_tbl_r,
            4,
            if new_tbl_r.contains(hx, hy) {
                t.accent_blue
            } else {
                blend_rgb(t.panel_bg, t.accent_blue, 0.22)
            },
        );
        canvas.draw_text_centered(
            new_tbl_r,
            self.tr("+ 建表", "+ Table"),
            if new_tbl_r.contains(hx, hy) {
                0xFFFFFF
            } else {
                t.accent_blue
            },
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((new_tbl_r, HitAction::DatabaseOpenNewTable));
        y += 28;

        // Tables & expanded columns
        let tables: Vec<_> = self
            .db_explorer
            .filtered_tables()
            .into_iter()
            .cloned()
            .collect();
        let active_tbl = self.db_explorer.active_table.clone();

        if tables.is_empty() {
            let msg = if self.db_explorer.is_running {
                self.tr("正在加载表结构...", "Loading schema...")
            } else {
                self.tr("暂无数据表 (点击 ↻ 刷新)", "No tables (click ↻ Sync)")
            };
            canvas.draw_text_ellipsis(
                rect.x + 8,
                y + 4,
                msg,
                t.text_muted,
                rect.w - 16,
                FontStyle::UiSmall,
            );
            y += 24;
        } else {
            let mut rendered_rows = 0usize;
            for tbl in tables.iter().skip(self.db_explorer.tree_scroll) {
                if y + 22 > rect.y + rect.h - 28 {
                    break;
                }
                let is_sel = active_tbl.as_deref() == Some(tbl.name.as_str());
                let is_exp = self.db_explorer.expanded_tables.contains(&tbl.name);
                let row_r = Rect::new(rect.x + 4, y, rect.w - 8, 21);
                if is_sel {
                    canvas.fill_rounded_rect(row_r, 4, blend_rgb(t.panel_bg, t.accent_blue, 0.28));
                } else if row_r.contains(hx, hy) {
                    canvas.fill_rounded_rect(row_r, 4, t.popup_hover_bg);
                }

                // Expand chevron
                let chev_r = Rect::new(row_r.x + 2, row_r.y + 2, 16, 17);
                canvas.draw_text_centered(
                    chev_r,
                    if is_exp { "▾" } else { "▸" },
                    t.text_muted,
                    FontStyle::UiSmall,
                );
                self.hit_regions.push((
                    chev_r,
                    HitAction::DatabaseToggleExpandTable(tbl.name.clone()),
                ));

                // Kind badge
                let (badge, bcol) = match tbl.kind {
                    DbObjectKind::Table => ("T", t.accent_blue),
                    DbObjectKind::View => ("V", t.syn_function),
                    DbObjectKind::Collection => ("C", t.run_green),
                    DbObjectKind::RedisKey => ("K", t.warning_yellow),
                };
                canvas.draw_text_styled(
                    row_r.x + 20,
                    row_r.y + 3,
                    badge,
                    bcol,
                    14,
                    FontStyle::UiSmall,
                );

                // Table name hit region (excluding chevron)
                let hint_w = if tbl.kind != DbObjectKind::Table && !tbl.meta_hint.is_empty() {
                    44
                } else {
                    0
                };
                let name_r = Rect::new(row_r.x + 34, row_r.y, row_r.w - 36, row_r.h);
                canvas.draw_text_ellipsis(
                    name_r.x,
                    row_r.y + 3,
                    &tbl.name,
                    if is_sel { 0xFFFFFF } else { t.text_primary },
                    (name_r.w - 4 - hint_w).max(20),
                    FontStyle::CodeMono,
                );
                if hint_w > 0 {
                    canvas.draw_text_ellipsis(
                        row_r.x + row_r.w - hint_w - 2,
                        row_r.y + 3,
                        &tbl.meta_hint,
                        t.text_muted,
                        hint_w,
                        FontStyle::UiSmall,
                    );
                }
                self.hit_regions
                    .push((name_r, HitAction::DatabaseInspectTable(tbl.name.clone())));
                y += 22;
                rendered_rows += 1;

                if is_exp {
                    if let Some(schema) = self.db_explorer.table_schemas.get(&tbl.name) {
                        for col in &schema.columns {
                            if y + 18 > rect.y + rect.h - 24 {
                                break;
                            }
                            let pk_prefix = if col.is_primary_key { "🔑 " } else { "· " };
                            let col_label = format!("{pk_prefix}{}: {}", col.name, col.data_type);
                            canvas.draw_text_ellipsis(
                                rect.x + 24,
                                y + 1,
                                &col_label,
                                if col.is_primary_key {
                                    t.warning_yellow
                                } else {
                                    t.text_secondary
                                },
                                rect.w - 30,
                                FontStyle::UiSmall,
                            );
                            y += 18;
                        }
                    }
                }
            }
            let _ = rendered_rows;
        }

        // Bottom: Detected project `.sql` scripts quick loader
        if !self.db_explorer.sql_files.is_empty() && y + 26 < rect.y + rect.h - 6 {
            let sep_y = (rect.y + rect.h - 46).max(y + 4);
            canvas.fill_rect(Rect::new(rect.x + 6, sep_y, rect.w - 12, 1), t.border_color);
            canvas.draw_text_styled(
                rect.x + 8,
                sep_y + 4,
                self.tr("项目 SQL 脚本", "Project SQL"),
                t.text_muted,
                rect.w - 16,
                FontStyle::UiSmall,
            );
            let sql_p = self.db_explorer.sql_files[0].clone();
            let fname = sql_p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("script.sql");
            let sr = Rect::new(rect.x + 6, sep_y + 20, rect.w - 12, 20);
            if sr.contains(hx, hy) {
                canvas.fill_rounded_rect(sr, 4, t.popup_hover_bg);
            }
            canvas.draw_text_ellipsis(
                sr.x + 4,
                sr.y + 2,
                &format!("📄 {fname} ({} total)", self.db_explorer.sql_files.len()),
                t.accent_blue,
                sr.w - 8,
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((sr, HitAction::DatabaseLoadSqlFile(sql_p)));
        }
    }

    fn render_db_right_workspace(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
        hx: i32,
        hy: i32,
        caret_vis: bool,
    ) {
        let t = self.theme;

        // 1. Sub-tab bar + Contextual Table Operations
        let bar = Rect::new(rect.x + 6, rect.y + 4, (rect.w - 12).max(100), 26);
        let mut tx = bar.x;
        for (idx, lbl) in [
            (0u8, self.tr("📊 数据表 Data", "📊 Data")),
            (1u8, self.tr("🧱 表结构 Structure", "🧱 Structure")),
            (2u8, self.tr(">_ SQL 控制台", ">_ SQL Console")),
        ] {
            let active = matches!(
                (idx, self.db_explorer.right_tab),
                (0, DbRightViewTab::Data)
                    | (1, DbRightViewTab::Structure)
                    | (2, DbRightViewTab::SqlConsole)
            );
            let w_tab = 104;
            let b = Rect::new(tx, bar.y + 2, w_tab, 22);
            canvas.fill_rounded_rect(
                b,
                4,
                if active {
                    t.editor_selection_bg
                } else if b.contains(hx, hy) {
                    t.popup_hover_bg
                } else {
                    t.panel_bg
                },
            );
            canvas.draw_text_centered(
                b,
                lbl,
                if active { 0xFFFFFF } else { t.text_secondary },
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((b, HitAction::DatabaseSwitchRightTab(idx)));
            tx += w_tab + 6;
        }

        // Right contextual buttons
        let has_table = self.db_explorer.active_table.is_some();
        let has_rows = self
            .db_explorer
            .last_result
            .as_ref()
            .is_some_and(|r| !r.columns.is_empty());
        let mut rx = bar.x + bar.w;

        match self.db_explorer.right_tab {
            DbRightViewTab::Data => {
                if has_rows {
                    let exp_r = Rect::new(rx - 74, bar.y + 2, 74, 22);
                    rx -= 80;
                    canvas.stroke_rounded_rect(exp_r, 4, t.border_color, t.panel_bg);
                    canvas.draw_text_centered(exp_r, "CSV 导出", t.text_secondary, FontStyle::UiSmall);
                    self.hit_regions.push((exp_r, HitAction::DatabaseExportCsv));
                }
                if has_table {
                    if let (Some(sr), Some(sc)) =
                        (self.db_explorer.selected_row, self.db_explorer.selected_col)
                    {
                        let edit_r = Rect::new(rx - 66, bar.y + 2, 66, 22);
                        rx -= 72;
                        canvas.stroke_rounded_rect(edit_r, 4, t.accent_blue, t.panel_bg);
                        canvas.draw_text_centered(
                            edit_r,
                            self.tr("✏ 改值", "✏ Edit"),
                            t.accent_blue,
                            FontStyle::UiSmall,
                        );
                        self.hit_regions
                            .push((edit_r, HitAction::DatabaseStartEditCell(sr, sc)));
                    }
                    if self.db_explorer.selected_row.is_some() {
                        let del_r = Rect::new(rx - 68, bar.y + 2, 68, 22);
                        rx -= 74;
                        canvas.stroke_rounded_rect(del_r, 4, t.breakpoint_red, t.panel_bg);
                        canvas.draw_text_centered(
                            del_r,
                            self.tr("- 删行", "- Del Row"),
                            t.breakpoint_red,
                            FontStyle::UiSmall,
                        );
                        self.hit_regions
                            .push((del_r, HitAction::DatabaseConfirmDeleteSelectedRow));
                    }
                    let add_r = Rect::new(rx - 68, bar.y + 2, 68, 22);
                    canvas.fill_rounded_rect(add_r, 4, t.run_green);
                    canvas.draw_text_centered(
                        add_r,
                        self.tr("+ 加行", "+ Add Row"),
                        0x101418,
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((add_r, HitAction::DatabaseOpenAddRow));
                }
            }
            DbRightViewTab::Structure => {
                if let Some(tbl) = self.db_explorer.active_table.clone() {
                    let drop_r = Rect::new(rx - 74, bar.y + 2, 74, 22);
                    rx -= 80;
                    canvas.stroke_rounded_rect(drop_r, 4, t.breakpoint_red, t.panel_bg);
                    canvas.draw_text_centered(
                        drop_r,
                        self.tr("删表 Drop", "Drop"),
                        t.breakpoint_red,
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((drop_r, HitAction::DatabaseConfirmDropTable(tbl.clone())));

                    let trunc_r = Rect::new(rx - 78, bar.y + 2, 78, 22);
                    rx -= 84;
                    canvas.stroke_rounded_rect(trunc_r, 4, t.warning_yellow, t.panel_bg);
                    canvas.draw_text_centered(
                        trunc_r,
                        self.tr("清空表", "Truncate"),
                        t.warning_yellow,
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((trunc_r, HitAction::DatabaseConfirmTruncateTable(tbl)));

                    let add_col_r = Rect::new(rx - 82, bar.y + 2, 82, 22);
                    canvas.fill_rounded_rect(add_col_r, 4, t.accent_blue);
                    canvas.draw_text_centered(
                        add_col_r,
                        self.tr("+ 添加列", "+ Column"),
                        0xFFFFFF,
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((add_col_r, HitAction::DatabaseOpenAddColumn));
                }
            }
            DbRightViewTab::SqlConsole => {
                let run_r = Rect::new(rx - 134, bar.y + 2, 134, 22);
                canvas.fill_rounded_rect(run_r, 4, t.run_green);
                canvas.draw_text_centered(
                    run_r,
                    self.tr("▶ 执行 (Ctrl+Enter)", "▶ Run (Ctrl+Enter)"),
                    0x101418,
                    FontStyle::UiSmall,
                );
                self.hit_regions
                    .push((run_r, HitAction::DatabaseExecuteQuery));
            }
        }

        let content_y = bar.y + bar.h + 4;
        let content_h = (rect.y + rect.h - content_y - 4).max(30);
        let inner = Rect::new(rect.x + 6, content_y, (rect.w - 12).max(80), content_h);

        match self.db_explorer.right_tab {
            DbRightViewTab::Data => {
                self.render_db_data_tab(canvas, inner, hx, hy, caret_vis);
            }
            DbRightViewTab::Structure => {
                self.render_db_structure_tab(canvas, inner, hx, hy);
            }
            DbRightViewTab::SqlConsole => {
                self.render_db_sql_console_tab(canvas, inner, hx, hy, caret_vis);
            }
        }
    }

    fn render_db_data_tab(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
        hx: i32,
        hy: i32,
        caret_vis: bool,
    ) {
        let t = self.theme;
        let mut y = rect.y;

        // Filter & Pagination bar
        if rect.h >= 84 {
            let fbar = Rect::new(rect.x, y, rect.w, 24);
            let f_focused = self.focus == FocusTarget::DatabaseFilterInput;
            let page_controls_w = 180;
            let fbox = Rect::new(fbar.x, fbar.y, (fbar.w - page_controls_w - 8).max(80), 22);
            self.db_filter_input_rect = fbox;
            canvas.stroke_rounded_rect(
                fbox,
                4,
                if f_focused { t.accent_blue } else { t.border_color },
                t.editor_bg,
            );
            canvas.draw_text_styled(
                fbox.x + 6,
                fbox.y + 3,
                "WHERE",
                t.accent_blue,
                48,
                FontStyle::UiSmall,
            );
            let input_sub = Rect::new(fbox.x + 52, fbox.y, (fbox.w - 102).max(24), 22);
            self.db_explorer.filter_input.render_singleline(
                canvas,
                input_sub,
                4,
                fbox.y + 3,
                self.tr("过滤条件 (如 id > 10 或关键词)...", "WHERE filter or keyword..."),
                f_focused,
                caret_vis,
                t.text_primary,
                t.text_muted,
                t.editor_selection_bg,
                t.accent_blue,
                FontStyle::CodeMono,
            );
            self.hit_regions
                .push((input_sub, HitAction::DatabaseFocusFilterInput));

            let apply_r = Rect::new(fbox.x + fbox.w - 46, fbox.y + 2, 42, 18);
            canvas.fill_rounded_rect(apply_r, 3, blend_rgb(t.panel_bg, t.accent_blue, 0.25));
            canvas.draw_text_centered(apply_r, "Go", t.accent_blue, FontStyle::UiSmall);
            self.hit_regions
                .push((apply_r, HitAction::DatabaseApplyFilter));

            // Pagination
            let px = fbar.x + fbar.w - page_controls_w;
            let prev_r = Rect::new(px, fbar.y + 2, 46, 20);
            let page_r = Rect::new(px + 50, fbar.y + 2, 62, 20);
            let next_r = Rect::new(px + 116, fbar.y + 2, 46, 20);
            let clr_r = Rect::new(px + 165, fbar.y + 2, 16, 20);
            canvas.stroke_rounded_rect(prev_r, 3, t.border_color, t.panel_bg);
            canvas.draw_text_centered(prev_r, "< Prev", t.text_secondary, FontStyle::UiSmall);
            self.hit_regions
                .push((prev_r, HitAction::DatabasePageDelta(-1)));

            canvas.draw_text_centered(
                page_r,
                &format!("P.{}", self.db_explorer.page_index + 1),
                t.text_primary,
                FontStyle::UiSmall,
            );
            canvas.stroke_rounded_rect(next_r, 3, t.border_color, t.panel_bg);
            canvas.draw_text_centered(next_r, "Next >", t.text_secondary, FontStyle::UiSmall);
            self.hit_regions
                .push((next_r, HitAction::DatabasePageDelta(1)));

            if !self.db_explorer.filter_input.is_empty() {
                canvas.draw_text_centered(clr_r, "✕", t.text_muted, FontStyle::UiSmall);
                self.hit_regions
                    .push((clr_r, HitAction::DatabaseClearFilter));
            }

            y += 28;
        }

        // Inline cell edit bar (if editing a cell, also show quick NULL / Save / Cancel bar)
        if let Some(edit) = self.db_explorer.inline_cell_edit.clone() {
            let col_name = self
                .db_explorer
                .last_result
                .as_ref()
                .and_then(|r| r.columns.get(edit.col_idx))
                .cloned()
                .unwrap_or_else(|| format!("col#{}", edit.col_idx));
            let ebar = Rect::new(rect.x, y, rect.w, 24);
            canvas.fill_rounded_rect(ebar, 4, blend_rgb(t.panel_bg, t.accent_blue, 0.16));
            canvas.draw_text_ellipsis(
                ebar.x + 8,
                ebar.y + 4,
                &format!("✏ {}.{} [row {}]", edit.table, col_name, edit.row_idx + 1),
                t.accent_blue,
                180,
                FontStyle::UiSmall,
            );
            let ebox = Rect::new(ebar.x + 190, ebar.y + 2, (ebar.w - 350).max(80), 20);
            self.db_cell_edit_rect = ebox;
            let focused = self.focus == FocusTarget::DatabaseCellEditInput;
            canvas.stroke_rounded_rect(ebox, 3, t.accent_blue, t.editor_bg);
            if let Some(live_edit) = self.db_explorer.inline_cell_edit.as_mut() {
                live_edit.input.render_singleline(
                    canvas,
                    ebox,
                    6,
                    ebox.y + 2,
                    if live_edit.is_null { "NULL" } else { "" },
                    focused,
                    caret_vis,
                    t.text_primary,
                    t.warning_yellow,
                    t.editor_selection_bg,
                    t.accent_blue,
                    FontStyle::CodeMono,
                );
            }
            let null_r = Rect::new(ebox.x + ebox.w + 6, ebar.y + 2, 44, 20);
            let ok_r = Rect::new(null_r.x + 48, ebar.y + 2, 50, 20);
            let esc_r = Rect::new(ok_r.x + 54, ebar.y + 2, 46, 20);
            canvas.fill_rounded_rect(
                null_r,
                3,
                if edit.is_null {
                    t.warning_yellow
                } else {
                    t.panel_bg
                },
            );
            canvas.draw_text_centered(
                null_r,
                "NULL",
                if edit.is_null { 0x101418 } else { t.text_secondary },
                FontStyle::UiSmall,
            );
            self.hit_regions
                .push((null_r, HitAction::DatabaseToggleCellNull));

            canvas.fill_rounded_rect(ok_r, 3, t.run_green);
            canvas.draw_text_centered(ok_r, "Save", 0x101418, FontStyle::UiSmall);
            self.hit_regions
                .push((ok_r, HitAction::DatabaseCommitEditCell));

            canvas.stroke_rounded_rect(esc_r, 3, t.border_color, t.panel_bg);
            canvas.draw_text_centered(esc_r, "Esc", t.text_muted, FontStyle::UiSmall);
            self.hit_regions
                .push((esc_r, HitAction::DatabaseCancelEditCell));

            y += 28;
        }

        let grid_h = (rect.y + rect.h - y - 22).max(28);
        let grid_rect = Rect::new(rect.x, y, rect.w, grid_h);
        self.db_grid_rect = grid_rect;
        self.render_db_result_grid(canvas, grid_rect, hx, hy);

        // Footer status line
        let foot_y = grid_rect.y + grid_rect.h + 3;
        if let Some(res) = &self.db_explorer.last_result {
            if let Some(err) = &res.error {
                canvas.draw_text_ellipsis(
                    rect.x + 4,
                    foot_y,
                    err,
                    t.breakpoint_red,
                    rect.w - 8,
                    FontStyle::UiSmall,
                );
            } else {
                let tip = if self.db_explorer.active_table.is_some() {
                    format!(
                        "{}   ·   {}",
                        res.status_message,
                        self.tr("双击单元格可直接修改，点击列头排序", "Double-click cell to edit · Click header to sort")
                    )
                } else {
                    res.status_message.clone()
                };
                canvas.draw_text_ellipsis(
                    rect.x + 4,
                    foot_y,
                    &tip,
                    t.run_green,
                    rect.w - 8,
                    FontStyle::UiSmall,
                );
            }
        } else {
            canvas.draw_text_ellipsis(
                rect.x + 4,
                foot_y,
                self.tr("选择左侧数据表浏览数据，或切到 SQL 控制台执行自定义语句", "Select a table on the left or open SQL Console"),
                t.text_muted,
                rect.w - 8,
                FontStyle::UiSmall,
            );
        }
    }

    fn render_db_result_grid(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
        hx: i32,
        hy: i32,
    ) {
        let t = self.theme;
        canvas.fill_rounded_rect(rect, 4, t.editor_bg);
        canvas.stroke_rounded_rect(rect, 4, t.border_color, t.editor_bg);

        let Some(res) = self.db_explorer.last_result.clone() else {
            return;
        };
        if let Some(err) = &res.error {
            canvas.draw_text_ellipsis(
                rect.x + 12,
                rect.y + 14,
                err,
                t.breakpoint_red,
                rect.w - 24,
                FontStyle::CodeMono,
            );
            return;
        }
        if res.columns.is_empty() {
            canvas.draw_text_ellipsis(
                rect.x + 12,
                rect.y + 14,
                &res.status_message,
                t.run_green,
                rect.w - 24,
                FontStyle::UiSmall,
            );
            return;
        }

        let pk_set: std::collections::HashSet<&str> = self
            .db_explorer
            .active_table
            .as_ref()
            .and_then(|tbl| self.db_explorer.table_schemas.get(tbl))
            .map(|s| {
                s.columns
                    .iter()
                    .filter(|c| c.is_primary_key)
                    .map(|c| c.name.as_str())
                    .collect()
            })
            .unwrap_or_default();

        let gutter_w = 38;
        let start_col = self
            .db_explorer
            .result_scroll_x
            .min(res.columns.len().saturating_sub(1));
        let vis_cols = res.columns.len().saturating_sub(start_col);
        let avail_w = (rect.w - gutter_w - 4).max(80);
        let col_w = (avail_w / (vis_cols.min(8).max(1) as i32)).clamp(90, 220);

        // Header row
        let hdr_rect = Rect::new(rect.x + 1, rect.y + 1, rect.w - 2, 23);
        canvas.fill_rect(hdr_rect, t.panel_bg);
        canvas.draw_text_centered(
            Rect::new(rect.x + 1, rect.y + 1, gutter_w, 23),
            "#",
            t.text_muted,
            FontStyle::UiSmall,
        );

        let mut cx = rect.x + gutter_w;
        for c_idx in start_col..res.columns.len() {
            if cx + 30 > rect.x + rect.w - 2 {
                break;
            }
            let cw = col_w.min(rect.x + rect.w - 2 - cx);
            let col_name = &res.columns[c_idx];
            let cell_r = Rect::new(cx, rect.y + 1, cw, 23);
            if cell_r.contains(hx, hy) {
                canvas.fill_rect(cell_r, t.popup_hover_bg);
            }
            canvas.fill_rect(Rect::new(cx, rect.y + 3, 1, 19), t.border_color);
            let sort_mark = if self.db_explorer.sort_column.as_deref() == Some(col_name.as_str()) {
                if self.db_explorer.sort_desc {
                    " ▼"
                } else {
                    " ▲"
                }
            } else {
                ""
            };
            let pk_mark = if pk_set.contains(col_name.as_str()) {
                "🔑 "
            } else {
                ""
            };
            canvas.draw_text_ellipsis(
                cx + 6,
                rect.y + 4,
                &format!("{pk_mark}{col_name}{sort_mark}"),
                t.warning_yellow,
                cw - 10,
                FontStyle::CodeMonoBold,
            );
            self.hit_regions
                .push((cell_r, HitAction::DatabaseSortColumn(col_name.clone())));
            cx += cw;
        }
        canvas.fill_rect(Rect::new(rect.x + 1, rect.y + 24, rect.w - 2, 1), t.border_color);

        // Data rows
        let mut ry = rect.y + 25;
        let row_h = 21;
        for (offset_r, row) in res.rows.iter().skip(self.db_explorer.result_scroll).enumerate() {
            if ry + row_h > rect.y + rect.h - 2 {
                break;
            }
            let r_idx = self.db_explorer.result_scroll + offset_r;
            let row_sel = self.db_explorer.selected_row == Some(r_idx);
            let row_bg = if row_sel {
                blend_rgb(t.editor_bg, t.accent_blue, 0.20)
            } else if r_idx % 2 == 1 {
                blend_rgb(t.editor_bg, t.panel_bg, 0.35)
            } else {
                t.editor_bg
            };
            canvas.fill_rect(Rect::new(rect.x + 1, ry, rect.w - 2, row_h), row_bg);
            canvas.draw_text_centered(
                Rect::new(rect.x + 1, ry, gutter_w, row_h),
                &(r_idx + 1).to_string(),
                t.text_muted,
                FontStyle::UiSmall,
            );

            let mut cx = rect.x + gutter_w;
            for c_idx in start_col..res.columns.len() {
                if cx + 30 > rect.x + rect.w - 2 {
                    break;
                }
                let cw = col_w.min(rect.x + rect.w - 2 - cx);
                let cell_r = Rect::new(cx, ry, cw, row_h);
                let cell_sel =
                    row_sel && self.db_explorer.selected_col == Some(c_idx);
                if cell_sel {
                    canvas.stroke_rect_border(cell_r, t.accent_blue);
                }
                canvas.fill_rect(Rect::new(cx, ry, 1, row_h), t.border_color);
                let is_null = res.is_null(r_idx, c_idx);
                let val = row.get(c_idx).map(|s| s.as_str()).unwrap_or("");
                canvas.draw_text_ellipsis(
                    cx + 6,
                    ry + 3,
                    if is_null { "NULL" } else { val },
                    if is_null { t.text_muted } else { t.text_primary },
                    cw - 10,
                    FontStyle::CodeMono,
                );
                self.db_cell_rects.push((cell_r, r_idx, c_idx));
                self.hit_regions
                    .push((cell_r, HitAction::DatabaseSelectCell(r_idx, c_idx)));
                cx += cw;
            }
            ry += row_h;
        }
    }

    fn render_db_structure_tab(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
        _hx: i32,
        _hy: i32,
    ) {
        let t = self.theme;
        canvas.fill_rounded_rect(rect, 4, t.editor_bg);
        let Some(tbl) = self.db_explorer.active_table.clone() else {
            canvas.draw_text_styled(
                rect.x + 12,
                rect.y + 12,
                self.tr("请先在左侧选择一个数据表以查看表结构与 DDL", "Select a table on the left to view structure & DDL"),
                t.text_muted,
                rect.w - 24,
                FontStyle::UiSmall,
            );
            return;
        };
        let Some(schema) = self.db_explorer.table_schemas.get(&tbl).cloned() else {
            canvas.draw_text_styled(
                rect.x + 12,
                rect.y + 12,
                self.tr("正在加载表结构...", "Loading table schema..."),
                t.text_muted,
                rect.w - 24,
                FontStyle::UiSmall,
            );
            return;
        };

        let mut lines: Vec<(String, u32, Option<(String, String)>)> = Vec::new();
        lines.push((
            format!("Table `{}`  ({} columns)", schema.table_name, schema.columns.len()),
            t.accent_blue,
            None,
        ));
        for (i, c) in schema.columns.iter().enumerate() {
            let pk = if c.is_primary_key { "🔑 PK" } else { "    " };
            let nul = if c.nullable { "NULL" } else { "NOT NULL" };
            let def = c
                .default_value
                .as_deref()
                .map(|d| format!(" DEFAULT {d}"))
                .unwrap_or_default();
            let extra = if c.extra.is_empty() || c.extra == "PK" {
                String::new()
            } else {
                format!(" [{}]", c.extra)
            };
            lines.push((
                format!("{:>2}. {}  {:<18} {:<14} {}{}{}", i + 1, pk, c.name, c.data_type, nul, def, extra),
                if c.is_primary_key {
                    t.warning_yellow
                } else {
                    t.text_primary
                },
                Some((tbl.clone(), c.name.clone())),
            ));
        }
        if !schema.foreign_keys.is_empty() {
            lines.push(("Foreign Keys:".to_string(), t.syn_function, None));
            for fk in &schema.foreign_keys {
                lines.push((
                    format!("  {} -> {}.{}", fk.column, fk.ref_table, fk.ref_column),
                    t.text_secondary,
                    None,
                ));
            }
        }
        if !schema.indexes.is_empty() {
            lines.push(("Indexes:".to_string(), t.syn_function, None));
            for idx in &schema.indexes {
                let u = if idx.unique { "UNIQUE " } else { "" };
                lines.push((
                    format!("  {u}{} ({})", idx.name, idx.columns),
                    t.text_secondary,
                    None,
                ));
            }
        }
        if !schema.ddl.trim().is_empty() {
            lines.push(("DDL:".to_string(), t.run_green, None));
            for dl in schema.ddl.lines() {
                lines.push((format!("  {dl}"), t.text_muted, None));
            }
        }

        let mut y = rect.y + 8;
        for (txt, col, drop_col_target) in lines.iter().skip(self.db_explorer.structure_scroll) {
            if y + 20 > rect.y + rect.h - 4 {
                break;
            }
            let drop_w = if drop_col_target.is_some() { 58 } else { 0 };
            canvas.draw_text_ellipsis(
                rect.x + 10,
                y + 2,
                txt,
                *col,
                rect.w - 20 - drop_w,
                FontStyle::CodeMono,
            );
            if let Some((tbl_n, col_n)) = drop_col_target {
                let db = Rect::new(rect.x + rect.w - 64, y + 1, 54, 17);
                canvas.stroke_rounded_rect(db, 3, t.border_color, t.panel_bg);
                canvas.draw_text_centered(db, "Drop", t.breakpoint_red, FontStyle::UiSmall);
                self.hit_regions.push((
                    db,
                    HitAction::DatabaseDropColumn(tbl_n.clone(), col_n.clone()),
                ));
            }
            y += 20;
        }
    }

    fn render_db_sql_console_tab(
        &mut self,
        canvas: &mut SurfaceCanvas,
        rect: Rect,
        hx: i32,
        hy: i32,
        caret_vis: bool,
    ) {
        let t = self.theme;
        let sql_h = (rect.h / 3).clamp(48, 108);
        let sql_box = Rect::new(rect.x, rect.y, rect.w, sql_h);
        self.db_query_input_rect = sql_box;
        let focused = self.focus == FocusTarget::DatabaseQueryInput;
        canvas.stroke_rounded_rect(
            sql_box,
            5,
            if focused { t.accent_blue } else { t.border_color },
            t.editor_bg,
        );
        let text_r = Rect::new(
            sql_box.x + 8,
            sql_box.y + 6,
            (sql_box.w - 16).max(24),
            (sql_box.h - 12).max(18),
        );
        self.db_explorer.query_input.render_multiline(
            canvas,
            text_r,
            18,
            self.tr("输入 SQL 语句，Ctrl+Enter 执行...", "Write SQL here, press Ctrl+Enter to execute..."),
            focused,
            caret_vis,
            t.text_primary,
            t.text_muted,
            t.editor_selection_bg,
            t.accent_blue,
            FontStyle::CodeMono,
        );
        self.hit_regions
            .push((sql_box, HitAction::DatabaseFocusQueryInput));

        let mut y = sql_box.y + sql_box.h + 4;

        // Query history pills
        if !self.db_explorer.query_history.is_empty() && rect.h > 130 {
            let mut px = rect.x;
            for (i, q) in self.db_explorer.query_history.iter().take(4).enumerate() {
                let preview: String = q.split_whitespace().collect::<Vec<_>>().join(" ");
                let (tw, _) = canvas.measure_text(&preview, FontStyle::UiSmall);
                let pw = (tw + 14).clamp(64, 170);
                if px + pw > rect.x + rect.w {
                    break;
                }
                let pr = Rect::new(px, y, pw, 20);
                canvas.fill_rounded_rect(
                    pr,
                    3,
                    if pr.contains(hx, hy) {
                        t.popup_hover_bg
                    } else {
                        t.panel_bg
                    },
                );
                canvas.draw_text_ellipsis(
                    pr.x + 6,
                    pr.y + 2,
                    &preview,
                    t.text_secondary,
                    pw - 12,
                    FontStyle::UiSmall,
                );
                self.hit_regions
                    .push((pr, HitAction::DatabaseLoadHistorySql(i)));
                px += pw + 6;
            }
            y += 24;
        }

        let grid_h = (rect.y + rect.h - y).max(32);
        let grid_rect = Rect::new(rect.x, y, rect.w, grid_h);
        self.db_grid_rect = grid_rect;
        self.render_db_result_grid(canvas, grid_rect, hx, hy);
    }

    // ========================================================================
    // Database Modals (Connection / Add Row / New Table / Add Column / Confirm)
    // ========================================================================

    pub(crate) fn render_database_modal(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
        win_h: i32,
    ) {
        let Some(modal_snapshot) = self.db_explorer.modal.clone() else {
            return;
        };
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let caret_vis = self.caret_visible;

        canvas.fill_rect_alpha(Rect::new(0, 0, win_w, win_h), 0x000000, 132);
        let (mw, mh) = match &modal_snapshot.kind {
            DbModalKind::ConfirmDropTable(_)
            | DbModalKind::ConfirmTruncateTable(_)
            | DbModalKind::ConfirmDeleteRow(_) => (440, 170),
            DbModalKind::NewTable => (680.min((win_w - 40).max(360)), 440.min((win_h - 40).max(300))),
            DbModalKind::AddRow => (560.min((win_w - 40).max(340)), 420.min((win_h - 40).max(260))),
            DbModalKind::Connection { .. } => (600.min((win_w - 40).max(380)), 386.min((win_h - 40).max(320))),
            _ => (560.min((win_w - 40).max(340)), 320),
        };
        let rect = Rect::new((win_w - mw) / 2, (win_h - mh) / 2, mw, mh);
        self.active_overlay_rects.push(rect);
        canvas.fill_rounded_rect(rect, 10, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 10, t.accent_blue, t.popup_bg);

        let title = match &modal_snapshot.kind {
            DbModalKind::Connection { edit_idx } => {
                if edit_idx.is_some() {
                    self.tr("编辑数据库连接", "Edit Database Connection")
                } else {
                    self.tr("新建数据库连接", "New Database Connection")
                }
            }
            DbModalKind::AddRow => self.tr("插入新数据行 (Insert Row)", "Insert Row"),
            DbModalKind::NewTable => self.tr("可视化建表 (Create Table)", "Create Table"),
            DbModalKind::AddColumn => self.tr("添加数据列 (Add Column)", "Add Column"),
            DbModalKind::ConfirmDropTable(tbl) => {
                canvas.draw_text_ellipsis(
                    rect.x + 18,
                    rect.y + 16,
                    &format!("确认删除数据表 `{tbl}`? (不可恢复)"),
                    t.breakpoint_red,
                    mw - 36,
                    FontStyle::UiBold,
                );
                ""
            }
            DbModalKind::ConfirmTruncateTable(tbl) => {
                canvas.draw_text_ellipsis(
                    rect.x + 18,
                    rect.y + 16,
                    &format!("确认清空数据表 `{tbl}` 的所有行?"),
                    t.warning_yellow,
                    mw - 36,
                    FontStyle::UiBold,
                );
                ""
            }
            DbModalKind::ConfirmDeleteRow(r) => {
                canvas.draw_text_ellipsis(
                    rect.x + 18,
                    rect.y + 16,
                    &format!("确认删除第 {} 行数据?", r + 1),
                    t.breakpoint_red,
                    mw - 36,
                    FontStyle::UiBold,
                );
                ""
            }
        };
        if !title.is_empty() {
            canvas.draw_text_styled(
                rect.x + 18,
                rect.y + 14,
                title,
                t.text_primary,
                mw - 80,
                FontStyle::UiBold,
            );
        }

        let mut y = rect.y + 46;
        match &modal_snapshot.kind {
            DbModalKind::Connection { edit_idx } => {
                // Engine chips (2 rows x 5 columns for all 10 common database engines)
                let engines = DbEngineKind::all();
                let cols_per_row = 5i32;
                let gap = 6i32;
                let chip_w = ((mw - 36 - gap * (cols_per_row - 1)) / cols_per_row).max(74);
                for (i, &kind) in engines.iter().enumerate() {
                    let row = (i as i32) / cols_per_row;
                    let col = (i as i32) % cols_per_row;
                    let b = Rect::new(
                        rect.x + 18 + col * (chip_w + gap),
                        y + row * 28,
                        chip_w,
                        23,
                    );
                    let sel = modal_snapshot.conn_kind == kind;
                    canvas.fill_rounded_rect(
                        b,
                        4,
                        if sel {
                            t.editor_selection_bg
                        } else if b.contains(hx, hy) {
                            t.popup_hover_bg
                        } else {
                            t.panel_bg
                        },
                    );
                    canvas.draw_text_centered(
                        b,
                        kind.label(),
                        if sel { 0xFFFFFF } else { t.text_secondary },
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((b, HitAction::DatabaseModalSetEngine(kind)));
                }
                y += 64;

                let uri_placeholder = modal_snapshot.conn_kind.default_uri_example();
                let field_specs = [
                    (0usize, self.tr("连接名称", "Name"), "My Database"),
                    (
                        1usize,
                        self.tr("连接 URI / 文件路径", "URI / File Path"),
                        uri_placeholder,
                    ),
                    (
                        2usize,
                        self.tr("Docker / Podman 容器名 (可选回退)", "Docker / Podman Container (Optional)"),
                        "postgres / mysql / mongo",
                    ),
                ];
                for (fid, lbl, ph) in field_specs {
                    canvas.draw_text_styled(rect.x + 18, y, lbl, t.text_secondary, mw - 36, FontStyle::UiSmall);
                    let box_r = Rect::new(rect.x + 18, y + 18, mw - 36, 26);
                    let active = modal_snapshot.active_field == fid;
                    canvas.stroke_rounded_rect(
                        box_r,
                        4,
                        if active { t.accent_blue } else { t.border_color },
                        t.editor_bg,
                    );
                    if let Some(m) = self.db_explorer.modal.as_mut() {
                        let inp = match fid {
                            0 => &mut m.conn_name,
                            1 => &mut m.conn_target,
                            _ => &mut m.conn_docker,
                        };
                        inp.render_singleline(
                            canvas,
                            box_r,
                            8,
                            box_r.y + 4,
                            ph,
                            active,
                            caret_vis,
                            t.text_primary,
                            t.text_muted,
                            t.editor_selection_bg,
                            t.accent_blue,
                            FontStyle::CodeMono,
                        );
                    }
                    self.db_modal_field_rects.push((box_r, fid));
                    self.hit_regions
                        .push((box_r, HitAction::DatabaseModalFocusField(fid)));
                    y += 50;
                }

                // Modal inline Test Connection button
                let test_x = if edit_idx.is_some() {
                    rect.x + 112
                } else {
                    rect.x + 18
                };
                let test_b = Rect::new(test_x, rect.y + mh - 38, 92, 26);
                canvas.stroke_rounded_rect(test_b, 4, t.run_green, t.panel_bg);
                canvas.draw_text_centered(
                    test_b,
                    self.tr("⚡ 测试连接", "⚡ Test"),
                    t.run_green,
                    FontStyle::UiSmall,
                );
                self.hit_regions
                    .push((test_b, HitAction::DatabaseModalTestConnection));

                if let Some(idx) = edit_idx {
                    let del_b = Rect::new(rect.x + 18, rect.y + mh - 38, 86, 26);
                    canvas.stroke_rounded_rect(del_b, 4, t.breakpoint_red, t.panel_bg);
                    canvas.draw_text_centered(
                        del_b,
                        self.tr("删除连接", "Delete"),
                        t.breakpoint_red,
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((del_b, HitAction::DatabaseDeleteConnection(*idx)));
                }
            }
            DbModalKind::AddRow => {
                let cols = modal_snapshot.row_columns.clone();
                for (idx, col) in cols.iter().enumerate() {
                    if y + 32 > rect.y + mh - 52 {
                        break;
                    }
                    let lbl = format!(
                        "{}{} ({})",
                        if col.is_primary_key { "🔑 " } else { "" },
                        col.name,
                        col.data_type
                    );
                    canvas.draw_text_ellipsis(
                        rect.x + 18,
                        y + 4,
                        &lbl,
                        t.text_secondary,
                        170,
                        FontStyle::UiSmall,
                    );
                    let is_null = modal_snapshot.row_nulls.get(idx).copied().unwrap_or(false);
                    let box_r = Rect::new(rect.x + 194, y, (mw - 270).max(100), 24);
                    let active = modal_snapshot.active_field == idx;
                    canvas.stroke_rounded_rect(
                        box_r,
                        4,
                        if active { t.accent_blue } else { t.border_color },
                        t.editor_bg,
                    );
                    if let Some(m) = self.db_explorer.modal.as_mut() {
                        if let Some(inp) = m.row_values.get_mut(idx) {
                            let ph = if is_null {
                                "NULL"
                            } else if col.is_primary_key {
                                "AUTO"
                            } else {
                                ""
                            };
                            inp.render_singleline(
                                canvas,
                                box_r,
                                8,
                                box_r.y + 3,
                                ph,
                                active,
                                caret_vis,
                                t.text_primary,
                                t.text_muted,
                                t.editor_selection_bg,
                                t.accent_blue,
                                FontStyle::CodeMono,
                            );
                        }
                    }
                    self.db_modal_field_rects.push((box_r, idx));
                    self.hit_regions
                        .push((box_r, HitAction::DatabaseModalFocusField(idx)));

                    let null_r = Rect::new(box_r.x + box_r.w + 6, y, 48, 24);
                    canvas.fill_rounded_rect(
                        null_r,
                        4,
                        if is_null { t.warning_yellow } else { t.panel_bg },
                    );
                    canvas.draw_text_centered(
                        null_r,
                        "NULL",
                        if is_null { 0x101418 } else { t.text_secondary },
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((null_r, HitAction::DatabaseModalToggleRowNull(idx)));
                    y += 32;
                }
            }
            DbModalKind::NewTable => {
                canvas.draw_text_styled(
                    rect.x + 18,
                    y + 4,
                    self.tr("表名", "Table Name"),
                    t.text_secondary,
                    80,
                    FontStyle::UiSmall,
                );
                let tbox = Rect::new(rect.x + 98, y, mw - 230, 24);
                let t_active = modal_snapshot.active_field == 0;
                canvas.stroke_rounded_rect(
                    tbox,
                    4,
                    if t_active { t.accent_blue } else { t.border_color },
                    t.editor_bg,
                );
                if let Some(m) = self.db_explorer.modal.as_mut() {
                    m.new_table_name.render_singleline(
                        canvas,
                        tbox,
                        8,
                        tbox.y + 3,
                        "users",
                        t_active,
                        caret_vis,
                        t.text_primary,
                        t.text_muted,
                        t.editor_selection_bg,
                        t.accent_blue,
                        FontStyle::CodeMono,
                    );
                }
                self.db_modal_field_rects.push((tbox, 0));
                self.hit_regions
                    .push((tbox, HitAction::DatabaseModalFocusField(0)));

                let add_c = Rect::new(rect.x + mw - 122, y, 104, 24);
                canvas.fill_rounded_rect(add_c, 4, blend_rgb(t.panel_bg, t.accent_blue, 0.25));
                canvas.draw_text_centered(
                    add_c,
                    self.tr("+ 添加列", "+ Column"),
                    t.accent_blue,
                    FontStyle::UiSmall,
                );
                self.hit_regions
                    .push((add_c, HitAction::DatabaseModalAddTableCol));
                y += 32;

                let col_count = modal_snapshot.new_table_cols.len();
                for idx in 0..col_count {
                    if y + 28 > rect.y + mh - 110 {
                        break;
                    }
                    let fid_name = 1 + idx * 2;
                    let fid_def = 2 + idx * 2;
                    let name_r = Rect::new(rect.x + 18, y, 150, 22);
                    let type_r = Rect::new(name_r.x + 156, y, 108, 22);
                    let pk_r = Rect::new(type_r.x + 114, y, 40, 22);
                    let nn_r = Rect::new(pk_r.x + 46, y, 68, 22);
                    let def_r = Rect::new(nn_r.x + 74, y, (mw - 498).max(70), 22);
                    let rm_r = Rect::new(rect.x + mw - 42, y, 24, 22);

                    let name_act = modal_snapshot.active_field == fid_name;
                    canvas.stroke_rounded_rect(
                        name_r,
                        4,
                        if name_act { t.accent_blue } else { t.border_color },
                        t.editor_bg,
                    );
                    let def_act = modal_snapshot.active_field == fid_def;
                    canvas.stroke_rounded_rect(
                        def_r,
                        4,
                        if def_act { t.accent_blue } else { t.border_color },
                        t.editor_bg,
                    );
                    if let Some(m) = self.db_explorer.modal.as_mut() {
                        if let Some(col) = m.new_table_cols.get_mut(idx) {
                            col.name.render_singleline(
                                canvas,
                                name_r,
                                6,
                                name_r.y + 2,
                                "column",
                                name_act,
                                caret_vis,
                                t.text_primary,
                                t.text_muted,
                                t.editor_selection_bg,
                                t.accent_blue,
                                FontStyle::CodeMono,
                            );
                            col.default_val.render_singleline(
                                canvas,
                                def_r,
                                6,
                                def_r.y + 2,
                                "DEFAULT",
                                def_act,
                                caret_vis,
                                t.text_primary,
                                t.text_muted,
                                t.editor_selection_bg,
                                t.accent_blue,
                                FontStyle::CodeMono,
                            );
                        }
                    }
                    self.db_modal_field_rects.push((name_r, fid_name));
                    self.db_modal_field_rects.push((def_r, fid_def));
                    self.hit_regions
                        .push((name_r, HitAction::DatabaseModalFocusField(fid_name)));
                    self.hit_regions
                        .push((def_r, HitAction::DatabaseModalFocusField(fid_def)));

                    let col_draft = &modal_snapshot.new_table_cols[idx];
                    canvas.fill_rounded_rect(type_r, 4, t.panel_bg);
                    canvas.draw_text_centered(type_r, &col_draft.data_type, t.syn_type, FontStyle::UiSmall);
                    self.hit_regions
                        .push((type_r, HitAction::DatabaseModalCycleTableColType(idx)));

                    canvas.fill_rounded_rect(
                        pk_r,
                        4,
                        if col_draft.is_pk { t.warning_yellow } else { t.panel_bg },
                    );
                    canvas.draw_text_centered(
                        pk_r,
                        "PK",
                        if col_draft.is_pk { 0x101418 } else { t.text_muted },
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((pk_r, HitAction::DatabaseModalToggleTableColPk(idx)));

                    canvas.fill_rounded_rect(
                        nn_r,
                        4,
                        if col_draft.not_null {
                            t.editor_selection_bg
                        } else {
                            t.panel_bg
                        },
                    );
                    canvas.draw_text_centered(
                        nn_r,
                        "NOT NULL",
                        if col_draft.not_null { 0xFFFFFF } else { t.text_muted },
                        FontStyle::UiSmall,
                    );
                    self.hit_regions
                        .push((nn_r, HitAction::DatabaseModalToggleTableColNull(idx)));

                    canvas.draw_text_centered(rm_r, "✕", t.breakpoint_red, FontStyle::UiSmall);
                    self.hit_regions
                        .push((rm_r, HitAction::DatabaseModalRemoveTableCol(idx)));
                    y += 28;
                }

                // Live SQL preview
                let preview_cols: Vec<_> = modal_snapshot
                    .new_table_cols
                    .iter()
                    .filter(|c| !c.name.as_str().trim().is_empty())
                    .map(|c| {
                        (
                            c.name.as_str().trim().to_string(),
                            c.data_type.clone(),
                            c.is_pk,
                            c.not_null,
                            c.default_val.as_str().trim().to_string(),
                        )
                    })
                    .collect();
                let engine = self
                    .db_explorer
                    .active_profile()
                    .map(|p| p.kind)
                    .unwrap_or(DbEngineKind::Sqlite);
                let sql_prev = build_create_table_sql(
                    engine,
                    modal_snapshot.new_table_name.as_str().trim(),
                    &preview_cols,
                );
                let prev_r = Rect::new(rect.x + 18, rect.y + mh - 102, mw - 36, 54);
                canvas.fill_rounded_rect(prev_r, 4, t.editor_bg);
                let mut py = prev_r.y + 4;
                for line in sql_prev.lines().take(3) {
                    canvas.draw_text_ellipsis(
                        prev_r.x + 8,
                        py,
                        line,
                        t.text_muted,
                        prev_r.w - 16,
                        FontStyle::CodeMono,
                    );
                    py += 16;
                }
            }
            DbModalKind::AddColumn => {
                for (fid, lbl, ph) in [
                    (0usize, self.tr("列名", "Column Name"), "email"),
                    (1usize, self.tr("数据类型", "Data Type"), "TEXT / INTEGER / VARCHAR(255)"),
                    (2usize, self.tr("默认值 (可选)", "Default Value (Optional)"), "''"),
                ] {
                    canvas.draw_text_styled(rect.x + 18, y, lbl, t.text_secondary, mw - 36, FontStyle::UiSmall);
                    let box_r = Rect::new(rect.x + 18, y + 18, mw - 36, 26);
                    let active = modal_snapshot.active_field == fid;
                    canvas.stroke_rounded_rect(
                        box_r,
                        4,
                        if active { t.accent_blue } else { t.border_color },
                        t.editor_bg,
                    );
                    if let Some(m) = self.db_explorer.modal.as_mut() {
                        let inp = match fid {
                            0 => &mut m.add_col_name,
                            1 => &mut m.add_col_type,
                            _ => &mut m.add_col_default,
                        };
                        inp.render_singleline(
                            canvas,
                            box_r,
                            8,
                            box_r.y + 4,
                            ph,
                            active,
                            caret_vis,
                            t.text_primary,
                            t.text_muted,
                            t.editor_selection_bg,
                            t.accent_blue,
                            FontStyle::CodeMono,
                        );
                    }
                    self.db_modal_field_rects.push((box_r, fid));
                    self.hit_regions
                        .push((box_r, HitAction::DatabaseModalFocusField(fid)));
                    y += 50;
                }
                let nul_r = Rect::new(rect.x + 18, y, 130, 24);
                canvas.fill_rounded_rect(
                    nul_r,
                    4,
                    if modal_snapshot.add_col_nullable {
                        t.editor_selection_bg
                    } else {
                        t.panel_bg
                    },
                );
                canvas.draw_text_centered(
                    nul_r,
                    if modal_snapshot.add_col_nullable {
                        "☑ Nullable"
                    } else {
                        "☐ NOT NULL"
                    },
                    if modal_snapshot.add_col_nullable {
                        0xFFFFFF
                    } else {
                        t.text_secondary
                    },
                    FontStyle::UiSmall,
                );
                self.hit_regions
                    .push((nul_r, HitAction::DatabaseModalToggleAddColNull));
            }
            DbModalKind::ConfirmDropTable(_)
            | DbModalKind::ConfirmTruncateTable(_)
            | DbModalKind::ConfirmDeleteRow(_) => {
                canvas.draw_text_ellipsis(
                    rect.x + 18,
                    y + 4,
                    self.tr("该操作将直接作用于当前连接的数据库，确认继续执行吗？", "This action modifies the active database directly. Continue?"),
                    t.text_secondary,
                    mw - 36,
                    FontStyle::UiSmall,
                );
            }
        }

        if !modal_snapshot.status_msg.is_empty() {
            canvas.draw_text_ellipsis(
                rect.x + 18,
                rect.y + mh - 64,
                &modal_snapshot.status_msg,
                if modal_snapshot.status_is_error {
                    t.breakpoint_red
                } else {
                    t.run_green
                },
                mw - 36,
                FontStyle::UiSmall,
            );
        }

        // Bottom Submit & Cancel buttons
        let cancel_r = Rect::new(rect.x + mw - 188, rect.y + mh - 38, 76, 26);
        let submit_r = Rect::new(rect.x + mw - 104, rect.y + mh - 38, 86, 26);
        canvas.stroke_rounded_rect(cancel_r, 5, t.border_color, t.panel_bg);
        canvas.draw_text_centered(
            cancel_r,
            self.tr("取消", "Cancel"),
            t.text_secondary,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((cancel_r, HitAction::DatabaseModalCancel));

        let submit_bg = if matches!(
            modal_snapshot.kind,
            DbModalKind::ConfirmDropTable(_)
                | DbModalKind::ConfirmTruncateTable(_)
                | DbModalKind::ConfirmDeleteRow(_)
        ) {
            t.breakpoint_red
        } else if submit_r.contains(hx, hy) {
            blend_rgb(t.accent_blue, 0xFFFFFF, 0.15)
        } else {
            t.accent_blue
        };
        canvas.fill_rounded_rect(submit_r, 5, submit_bg);
        canvas.draw_text_centered(
            submit_r,
            self.tr("确认", "Confirm"),
            0xFFFFFF,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((submit_r, HitAction::DatabaseModalSubmit));
    }

    pub(crate) fn render_database_profile_switcher(
        &mut self,
        canvas: &mut SurfaceCanvas,
        win_w: i32,
        win_h: i32,
    ) {
        let t = self.theme;
        let (hx, hy) = self.hover_pos;
        let profiles = self.db_explorer.profiles.clone();
        let row_h = 40i32;
        let mw = 520.min((win_w - 40).max(320));
        let max_rows = ((win_h - 140) / row_h).clamp(4, 11) as usize;
        let list_h = (profiles.len().min(max_rows).max(1) as i32) * row_h;
        let mh = (78 + list_h).min((win_h - 60).max(180));
        let rect = Rect::new((win_w - mw) / 2, (win_h - mh) / 2, mw, mh);

        self.active_overlay_rects.push(rect);
        self.overlay_hit_start = self.overlay_hit_start.min(self.hit_regions.len());

        canvas.fill_rounded_shadow(rect, 10);
        canvas.fill_rounded_rect(rect, 10, t.popup_bg);
        canvas.stroke_rounded_rect(rect, 10, t.accent_blue, t.popup_bg);

        let title = format!(
            "{} ({})",
            self.tr("数据源与 Docker 数据库", "Data Sources & Docker Databases"),
            profiles.len()
        );
        canvas.draw_text_styled(
            rect.x + 14,
            rect.y + 11,
            &title,
            t.text_primary,
            mw - 180,
            FontStyle::UiBold,
        );

        let scan_r = Rect::new(rect.x + mw - 160, rect.y + 8, 72, 22);
        canvas.stroke_rounded_rect(scan_r, 4, t.border_color, t.panel_bg);
        canvas.draw_text_centered(
            scan_r,
            if self.db_explorer.is_discovering {
                "⏳..."
            } else {
                self.tr("🔍 扫描", "🔍 Scan")
            },
            t.warning_yellow,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((scan_r, HitAction::DatabaseScanSources));

        let add_r = Rect::new(rect.x + mw - 82, rect.y + 8, 70, 22);
        canvas.fill_rounded_rect(add_r, 4, t.accent_blue);
        canvas.draw_text_centered(
            add_r,
            self.tr("+ 新建", "+ New"),
            0xFFFFFF,
            FontStyle::UiSmall,
        );
        self.hit_regions
            .push((add_r, HitAction::DatabaseOpenAddConnection));

        canvas.fill_rect(
            Rect::new(rect.x + 10, rect.y + 36, mw - 20, 1),
            t.border_color,
        );

        let mut y = rect.y + 42;
        for (idx, p) in profiles.iter().take(max_rows).enumerate() {
            let row_r = Rect::new(rect.x + 10, y, mw - 20, row_h - 4);
            let is_active = idx == self.db_explorer.active_profile_idx;
            if is_active {
                canvas.fill_rounded_rect(row_r, 6, blend_rgb(t.popup_bg, t.accent_blue, 0.25));
            } else if row_r.contains(hx, hy) {
                canvas.fill_rounded_rect(row_r, 6, t.popup_hover_bg);
            }

            // Engine badge pill
            let eng_r = Rect::new(row_r.x + 6, row_r.y + 7, 54, 20);
            canvas.fill_rounded_rect(eng_r, 4, t.panel_bg);
            canvas.draw_text_centered(eng_r, p.kind.short_badge(), t.accent_blue, FontStyle::UiSmall);

            // Running / source prefix + name
            let status_dot = match p.runtime_running {
                Some(true) => "● ",
                Some(false) => "○ ",
                None => "",
            };
            let src_icon = match p.source {
                DbDiscoverySource::DockerContainer | DbDiscoverySource::PodmanContainer => "🐳 ",
                _ => "",
            };
            let title_line = format!("{status_dot}{src_icon}{}", p.name);
            canvas.draw_text_ellipsis(
                row_r.x + 68,
                row_r.y + 3,
                &title_line,
                if is_active { 0xFFFFFF } else { t.text_primary },
                row_r.w - 148,
                FontStyle::UiBold,
            );
            let detail_line = if p.source_detail.is_empty() {
                p.target.as_str()
            } else {
                p.source_detail.as_str()
            };
            canvas.draw_text_ellipsis(
                row_r.x + 68,
                row_r.y + 19,
                detail_line,
                t.text_muted,
                row_r.w - 148,
                FontStyle::UiSmall,
            );

            // Source badge on right
            let badge_r = Rect::new(row_r.x + row_r.w - 72, row_r.y + 8, 64, 19);
            canvas.fill_rounded_rect(badge_r, 4, t.window_bg);
            let badge_col = match p.source {
                DbDiscoverySource::DockerContainer | DbDiscoverySource::PodmanContainer => {
                    t.accent_blue
                }
                DbDiscoverySource::LocalService => t.run_green,
                _ => t.text_secondary,
            };
            canvas.draw_text_centered(badge_r, p.source.badge(), badge_col, FontStyle::UiSmall);

            self.hit_regions
                .push((row_r, HitAction::DatabaseSelectProfile(idx)));
            y += row_h;
        }
    }
}
