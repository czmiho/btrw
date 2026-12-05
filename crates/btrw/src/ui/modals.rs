use super::{Palette, centered_rect, truncate};
use crate::app::{
    App, ExportFocus, ExportPatchState, ExportScope, SaveAsFocus, SaveAsState, SpaceReportState,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use btrw_core::compare::{format_mode, human_size};
use btrw_core::config::ReflinkMode;
use btrw_core::fs_safe::format_datetime_local;
use btrw_core::restore::RestorePlan;

pub(super) fn draw_saveas_modal(frame: &mut Frame<'_>, app: &mut App, pal: &Palette, state: &SaveAsState) {
    let popup = centered_rect(76, 72, frame.area());
    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .title(format!(" {} ", app.catalog.t("restore-saveas-title")))
        .title_bottom(format!(" {} ", app.catalog.t("restore-saveas-hint")))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .style(Style::default().bg(Color::Black).fg(Color::White));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(inner);

    // 1. Directory picker tree.
    app.layout.modal = chunks[0];
    let dir_focused = state.focus == SaveAsFocus::DirTree;
    let mut items = Vec::with_capacity(state.total_dir_items());
    if state.has_parent() {
        items.push(ListItem::new(Line::from(Span::styled(
            " ../",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))));
    }
    for sub in &state.subdirs {
        items.push(ListItem::new(format!(
            " ├─ {}/",
            btrw_core::fs_safe::format_os_display(sub)
        )));
    }
    let mut list_state = ListState::default();
    if !items.is_empty() {
        list_state.select(Some(state.dir_selected.min(items.len() - 1)));
    }
    let dir_title = app.catalog.t_args(
        "restore-saveas-dir",
        &[("dir", state.current_dir.display().to_string().into())],
    );
    let dir_list = List::new(items)
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .highlight_style(if dir_focused {
            Style::default()
                .bg(pal.selected_bg)
                .fg(pal.selected_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(Color::DarkGray).fg(Color::White)
        })
        .block(
            Block::default()
                .title(format!(" {dir_title} "))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if dir_focused {
                    Color::Yellow
                } else {
                    Color::DarkGray
                })),
        );
    frame.render_stateful_widget(dir_list, chunks[0], &mut list_state);
    app.modal_scroll = list_state.offset();

    // 2. Filename input with visible cursor.
    let name_focused = state.focus == SaveAsFocus::Filename;
    let chars: Vec<char> = state.filename.chars().collect();
    let cur = state.cursor.min(chars.len());
    let before: String = chars[..cur].iter().collect();
    let (at_cur, after): (String, String) = if cur < chars.len() {
        (
            chars[cur].to_string(),
            chars[cur + 1..].iter().collect(),
        )
    } else {
        (" ".to_string(), String::new())
    };
    let name_line = if name_focused {
        Line::from(vec![
            Span::raw(" "),
            Span::styled(before, Style::default().fg(Color::Yellow)),
            Span::styled(
                at_cur,
                Style::default()
                    .bg(Color::Yellow)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(after, Style::default().fg(Color::Yellow)),
        ])
    } else {
        Line::from(Span::styled(
            format!(" {}", state.filename),
            Style::default().fg(Color::White),
        ))
    };

    let name_box = Paragraph::new(name_line).block(
        Block::default()
            .title(format!(" {} ", app.catalog.t("restore-saveas-name")))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if name_focused {
                Color::Yellow
            } else {
                Color::DarkGray
            })),
    );
    frame.render_widget(name_box, chunks[1]);

    // 3. Live full target preview.
    let preview = state
        .full_dest_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "—".to_string());
    let target_line = Paragraph::new(format!(
        " {}",
        app.catalog
            .t_args("restore-saveas-target", &[("path", preview.into())])
    ))
    .style(Style::default().fg(Color::Cyan));
    frame.render_widget(target_line, chunks[2]);
}

pub(super) fn draw_restore_confirm_modal(frame: &mut Frame<'_>, app: &App, plan: &RestorePlan) {
    let popup = centered_rect(76, 56, frame.area());
    frame.render_widget(Clear, popup);

    let (warn_text, warn_color) = if plan.dest_sig.is_some() {
        (app.catalog.t("restore-warn-overwrite"), Color::Red)
    } else {
        (app.catalog.t("restore-warn-new"), Color::Green)
    };

    let src_meta = format!(
        "{}  {}  {}:{}  {}",
        human_size(plan.source_sig.size),
        format_mode(plan.source_sig.mode),
        plan.source_sig.uid,
        plan.source_sig.gid,
        format_datetime_local(plan.source_sig.mtime_sec)
    );
    let dst_meta = match &plan.dest_sig {
        Some(s) => format!(
            "{}  {}  {}:{}  {}",
            human_size(s.size),
            format_mode(s.mode),
            s.uid,
            s.gid,
            format_datetime_local(s.mtime_sec)
        ),
        None => "—".to_string(),
    };
    let bak_opt = if app.config.restore.create_backup {
        app.catalog.t("restore-opt-backup-on")
    } else {
        app.catalog.t("restore-opt-backup-off")
    };
    let ref_opt = match app.config.restore.use_reflink {
        ReflinkMode::Auto => app.catalog.t("restore-opt-reflink-auto"),
        ReflinkMode::Never => app.catalog.t("restore-opt-reflink-never"),
    };

    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  {warn_text}"),
            Style::default()
                .fg(warn_color)
                .add_modifier(Modifier::BOLD),
        )),
    ];
    if let Some(ds) = &plan.dest_sig
        && ds.nlink > 1
    {
        let hl_msg = app
            .catalog
            .t_args("restore-warn-hardlink", &[("nlink", (ds.nlink as i64).into())]);
        lines.push(Line::from(Span::styled(
            format!("  {hl_msg}"),
            Style::default().fg(Color::Yellow),
        )));
    }
    lines.extend([
        Line::from(""),
        Line::from(vec![
            Span::styled(
                format!("  {:<18} ", app.catalog.t("restore-label-source")),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw(format!(
                "{} / {}",
                plan.source_label,
                plan.rel_path.display()
            )),
        ]),
        Line::from(vec![
            Span::styled(
                format!("  {:<18} ", app.catalog.t("restore-label-dest")),
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                plan.dest_path.display().to_string(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                format!("  {:<18} ", app.catalog.t("restore-label-src-meta")),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw(src_meta),
        ]),
        Line::from(vec![
            Span::styled(
                format!("  {:<18} ", app.catalog.t("restore-label-dst-meta")),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw(dst_meta),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                format!("  {:<18} ", app.catalog.t("restore-label-options")),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw(format!("{bak_opt}  |  {ref_opt}")),
        ]),
    ]);

    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .block(
            Block::default()
                .title(format!(" {} ", app.catalog.t("restore-title")))
                .title_bottom(format!(" {} ", app.catalog.t("restore-confirm-hint")))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(warn_color)),
        );
    frame.render_widget(paragraph, popup);
}

pub(super) fn draw_export_patch_modal(
    frame: &mut Frame<'_>,
    app: &mut App,
    pal: &Palette,
    state: &ExportPatchState,
) {
    let popup = centered_rect(76, 76, frame.area());
    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .title(format!(" {} ", app.catalog.t("export-title")))
        .title_bottom(format!(" {} ", app.catalog.t("export-hint")))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .style(Style::default().bg(Color::Black).fg(Color::White));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .split(inner);

    // 1. Scope selector toggle.
    let scope_focused = state.focus == ExportFocus::Scope;
    let sel_name = state
        .selected_row
        .as_ref()
        .map(|r| r.name.clone())
        .unwrap_or_else(|| "/".to_string());
    let cur_dir_label = if app.rel_dir.as_os_str().is_empty() {
        "/".to_string()
    } else {
        format!("/{}", app.rel_dir.display())
    };
    let scope_text = match state.scope {
        ExportScope::SelectedObject => app
            .catalog
            .t_args("export-scope-selected", &[("name", sel_name.into())]),
        ExportScope::CurrentDir => app
            .catalog
            .t_args("export-scope-dir", &[("dir", cur_dir_label.into())]),
        ExportScope::WholeSnapshot => app.catalog.t("export-scope-snapshot"),
    };
    let scope_box = Paragraph::new(Line::from(vec![
        Span::raw(" ◀ "),
        Span::styled(
            scope_text,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ▶"),
    ]))
    .block(
        Block::default()
            .title(format!(" {} ", app.catalog.t("export-scope-label")))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if scope_focused {
                Color::Yellow
            } else {
                Color::DarkGray
            })),
    );
    frame.render_widget(scope_box, chunks[0]);

    // 2. Directory picker tree.
    app.layout.modal = chunks[1];
    let dir_focused = state.focus == ExportFocus::DirTree;
    let mut items = Vec::with_capacity(state.total_dir_items());
    if state.has_parent() {
        items.push(ListItem::new(Line::from(Span::styled(
            " ../",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))));
    }
    for sub in &state.subdirs {
        items.push(ListItem::new(format!(
            " ├─ {}/",
            btrw_core::fs_safe::format_os_display(sub)
        )));
    }
    let mut list_state = ListState::default();
    if !items.is_empty() {
        list_state.select(Some(state.dir_selected.min(items.len() - 1)));
    }
    let dir_title = app.catalog.t_args(
        "restore-saveas-dir",
        &[("dir", state.current_dir.display().to_string().into())],
    );
    let dir_list = List::new(items)
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .highlight_style(if dir_focused {
            Style::default()
                .bg(pal.selected_bg)
                .fg(pal.selected_fg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().bg(Color::DarkGray).fg(Color::White)
        })
        .block(
            Block::default()
                .title(format!(" {dir_title} "))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if dir_focused {
                    Color::Yellow
                } else {
                    Color::DarkGray
                })),
        );
    frame.render_stateful_widget(dir_list, chunks[1], &mut list_state);
    app.modal_scroll = list_state.offset();

    // 3. Filename input with visible cursor.
    let name_focused = state.focus == ExportFocus::Filename;
    let chars: Vec<char> = state.filename.chars().collect();
    let cur = state.cursor.min(chars.len());
    let before: String = chars[..cur].iter().collect();
    let (at_cur, after): (String, String) = if cur < chars.len() {
        (chars[cur].to_string(), chars[cur + 1..].iter().collect())
    } else {
        (" ".to_string(), String::new())
    };
    let name_line = if name_focused {
        Line::from(vec![
            Span::raw(" "),
            Span::styled(before, Style::default().fg(Color::Yellow)),
            Span::styled(
                at_cur,
                Style::default()
                    .bg(Color::Yellow)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(after, Style::default().fg(Color::Yellow)),
        ])
    } else {
        Line::from(Span::styled(
            format!(" {}", state.filename),
            Style::default().fg(Color::White),
        ))
    };
    let name_box = Paragraph::new(name_line).block(
        Block::default()
            .title(format!(" {} ", app.catalog.t("restore-saveas-name")))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if name_focused {
                Color::Yellow
            } else {
                Color::DarkGray
            })),
    );
    frame.render_widget(name_box, chunks[2]);

    // 4. Live full target preview.
    let preview = state
        .full_dest_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "—".to_string());
    let target_line = Paragraph::new(format!(
        " {}",
        app.catalog
            .t_args("restore-saveas-target", &[("path", preview.into())])
    ))
    .style(Style::default().fg(Color::Cyan));
    frame.render_widget(target_line, chunks[3]);
}

pub(super) fn draw_config_modal(frame: &mut Frame<'_>, app: &mut App, pal: &Palette, selected: usize) {
    let popup = centered_rect(70, 65, frame.area());
    app.layout.modal = popup;
    frame.render_widget(Clear, popup);

    let items: Vec<ListItem<'_>> = (0..App::CONFIG_ITEM_COUNT)
        .map(|i| {
            let (label, value) = app.config_item_row(i);
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {:<42}", truncate(&label, 42)), Style::default().fg(Color::White)),
                Span::styled(
                    format!("[{value}]"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
            ]))
        })
        .collect();

    let mut state = ListState::default();
    state.select(Some(selected.min(items.len().saturating_sub(1))));

    let list = List::new(items)
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .highlight_style(
            Style::default()
                .bg(pal.selected_bg)
                .fg(pal.selected_fg)
                .add_modifier(Modifier::BOLD),
        )
        .block(
            Block::default()
                .title(format!(" {} ", app.catalog.t("config-title")))
                .title_bottom(format!(" {} ", app.catalog.t("config-hint")))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow)),
        );
    frame.render_stateful_widget(list, popup, &mut state);
    app.modal_scroll = state.offset();
}

pub(super) fn draw_info_modal(frame: &mut Frame<'_>, app: &App, scroll: usize) {
    let popup = centered_rect(76, 75, frame.area());
    frame.render_widget(Clear, popup);

    let mut lines: Vec<Line<'_>> = Vec::new();
    lines.push(Line::from(Span::styled(
        app.catalog.t_args(
            "info-errors-hdr",
            &[("count", (app.compare.errors.len() as i64).into())],
        ),
        Style::default()
            .fg(Color::Red)
            .add_modifier(Modifier::BOLD),
    )));
    if app.compare.errors.is_empty() {
        lines.push(Line::from(format!("  {}", app.catalog.t("info-none"))));
    } else {
        for err in &app.compare.errors {
            lines.push(Line::from(format!("  {err}")));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        app.catalog.t_args(
            "info-excluded-hdr",
            &[("count", (app.compare.excluded.len() as i64).into())],
        ),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    if app.compare.excluded.is_empty() {
        lines.push(Line::from(format!("  {}", app.catalog.t("info-none"))));
    } else {
        for ex in &app.compare.excluded {
            lines.push(Line::from(format!("  {ex}")));
        }
    }

    let height = popup.height.saturating_sub(2) as usize;
    let visible: Vec<Line<'_>> = lines.into_iter().skip(scroll).take(height).collect();
    let paragraph = Paragraph::new(visible)
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .block(
            Block::default()
                .title(format!(" {} ", app.catalog.t("info-title")))
                .title_bottom(format!(" {} ", app.catalog.t("info-hint")))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        );
    frame.render_widget(paragraph, popup);
}


pub(super) fn draw_help_modal(frame: &mut Frame<'_>, app: &App, _pal: &Palette) {
    let popup = centered_rect(68, 70, frame.area());
    frame.render_widget(Clear, popup);

    let paragraph = Paragraph::new(app.catalog.t("help-body"))
        .wrap(Wrap { trim: false })
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .block(
            Block::default()
                .title(format!(" {} ", app.catalog.t("help-title")))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow)),
        );
    frame.render_widget(paragraph, popup);
}

pub(super) fn draw_space_report_modal(
    frame: &mut Frame<'_>,
    app: &App,
    state: &SpaceReportState,
) {
    let popup = centered_rect(82, 90, frame.area());
    frame.render_widget(Clear, popup);

    let mut lines: Vec<Line<'_>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            format!(" {} ", app.catalog.t("space-target-label")),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            state.target_path.display().to_string(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    if state.running {
        lines.push(Line::from(""));
        if let Some((attempt, max, ref reason)) = state.retry_attempt {
            let reason_txt = if reason.is_empty() {
                app.catalog.t("space-retry-default-reason")
            } else {
                reason.clone()
            };
            lines.push(Line::from(Span::styled(
                format!(
                    " {}",
                    app.catalog.t_args(
                        "space-retrying",
                        &[
                            ("attempt", (attempt as i64).into()),
                            ("max", (max as i64).into()),
                            ("reason", reason_txt.into()),
                        ],
                    )
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
        } else if state.progress_total > 0 {
            let kind = if state.current_is_snap {
                app.catalog.t("space-kind-snap")
            } else {
                app.catalog.t("space-kind-live")
            };
            lines.push(Line::from(Span::styled(
                format!(
                    " {}",
                    app.catalog.t_args(
                        "space-scanning-tree",
                        &[
                            ("done", (state.progress_done as i64).into()),
                            ("total", (state.progress_total as i64).into()),
                            ("id", (state.current_tree as i64).into()),
                            ("kind", kind.into()),
                        ],
                    )
                ),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                format!(" {}", app.catalog.t("space-scanning-init")),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" {}", app.catalog.t("space-sandbox-note")),
            Style::default().fg(Color::DarkGray),
        )));
    } else if let Some(Ok(rep)) = &state.result {
        let meta_summary = app.catalog.t_args(
            "space-summary-meta",
            &[
                ("gen", (rep.generation as i64).into()),
                ("snaps", (rep.snapshot_count as i64).into()),
                ("live", (rep.live_subvol_count as i64).into()),
                ("devs", (rep.device_count as i64).into()),
            ],
        );
        lines.push(Line::from(Span::styled(
            format!(" {meta_summary}"),
            Style::default().fg(Color::Cyan),
        )));
        lines.push(Line::from(""));

        let section = |key: &str| -> Line<'static> {
            Line::from(Span::styled(
                format!(" ── {} ──", app.catalog.t(key)),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
        };
        let row = |label_key: &str, bytes: u64, color: Color, bold: bool| -> Line<'static> {
            let lbl = app.catalog.t(label_key);
            let mut st = Style::default().fg(color);
            if bold {
                st = st.add_modifier(Modifier::BOLD);
            }
            Line::from(vec![
                Span::styled(format!("   {:<44}", truncate(&lbl, 44)), st),
                Span::styled(format!("{:>11}", human_size(bytes)), st),
                Span::styled(
                    format!("  ({bytes} B)"),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
        };

        // 0. Selected snapshot breakdown ([ / ] or ← / →), matched strictly by (FSID, tree_id)
        let selected_snap_entry: Option<(usize, usize, String, Option<&btrw_core::btrfs_space::PerSnapshotSpace>)> =
            if !state.timeline_snaps.is_empty() {
                let total = state.timeline_snaps.len();
                let idx = state.selected_snap_idx.min(total - 1);
                let (snap_fsid, tid, ref label) = state.timeline_snaps[idx];
                let matched = if snap_fsid == rep.fsid {
                    rep.find_snapshot(tid)
                } else {
                    None
                };
                Some((idx + 1, total, label.clone(), matched))
            } else if !rep.snapshots.is_empty() {
                let total = rep.snapshots.len();
                let idx = state.selected_snap_idx.min(total - 1);
                let ps = &rep.snapshots[idx];
                Some((idx + 1, total, format!("tree {}", ps.tree_id), Some(ps)))
            } else {
                None
            };

        if let Some((pos, total, label, maybe_ps)) = selected_snap_entry {
            let hdr = app.catalog.t_args(
                "space-sec-selected",
                &[
                    ("pos", (pos as i64).into()),
                    ("total", (total as i64).into()),
                    ("label", truncate(&label, 38).into()),
                ],
            );
            lines.push(Line::from(Span::styled(
                format!(" ── {hdr} ──"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            if let Some(ps) = maybe_ps {
                let excl_logical = ps
                    .exclusive_data_bytes
                    .saturating_add(ps.exclusive_metadata_bytes);
                lines.push(row(
                    "space-snap-total",
                    ps.total_data_bytes,
                    Color::White,
                    true,
                ));
                lines.push(row(
                    "space-snap-shared-live",
                    ps.shared_with_live_bytes,
                    Color::Cyan,
                    false,
                ));
                lines.push(row(
                    "space-snap-shared-snaps",
                    ps.shared_snaps_only_bytes,
                    Color::Gray,
                    false,
                ));
                let excl_lbl = app.catalog.t("space-snap-excl-logical");
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("   {:<44}", truncate(&excl_lbl, 44)),
                        Style::default()
                            .fg(Color::LightYellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{:>11}", human_size(excl_logical)),
                        Style::default()
                            .fg(Color::LightYellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "  (data {}, meta {})",
                            human_size(ps.exclusive_data_bytes),
                            human_size(ps.exclusive_metadata_bytes)
                        ),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
                lines.push(row(
                    "space-snap-excl-physical",
                    ps.exclusive_physical_bytes,
                    Color::Green,
                    true,
                ));
            } else {
                lines.push(Line::from(Span::styled(
                    format!("   {}", app.catalog.t("space-snap-not-found")),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines.push(Line::from(""));
        }

        // 1. Total
        lines.push(section("space-sec-total"));
        lines.push(row(
            "space-row-total-data",
            rep.total_allocated_data_bytes,
            Color::White,
            true,
        ));
        lines.push(row(
            "space-row-live-data",
            rep.live_data_bytes,
            Color::Gray,
            false,
        ));
        lines.push(row(
            "space-row-snap-data",
            rep.snapshot_data_bytes,
            Color::Gray,
            false,
        ));
        lines.push(Line::from(""));

        // 2. Shared
        lines.push(section("space-sec-shared"));
        lines.push(row(
            "space-row-shared-data",
            rep.shared_data_bytes,
            Color::Cyan,
            false,
        ));
        lines.push(Line::from(""));

        // 3. Private to snapshots
        lines.push(section("space-sec-private"));
        lines.push(row(
            "space-row-snap-only-data",
            rep.snapshot_only_data_bytes,
            Color::Yellow,
            true,
        ));
        lines.push(row(
            "space-row-snap-only-meta",
            rep.snapshot_only_metadata_bytes,
            Color::Yellow,
            false,
        ));
        lines.push(row(
            "space-row-overhead-logical",
            rep.snapshot_overhead_logical_bytes,
            Color::LightYellow,
            true,
        ));
        lines.push(row(
            "space-row-overhead-physical",
            rep.snapshot_overhead_physical_bytes,
            Color::Green,
            true,
        ));
        lines.push(Line::from(""));

        // 4. Directly reported by Btrfs kernel
        let kernel_hdr_key = if rep.attempts > 1 {
            "space-sec-kernel-discovery"
        } else {
            "space-sec-kernel"
        };
        lines.push(section(kernel_hdr_key));
        lines.push(row(
            "space-row-kernel-devs",
            rep.kernel_total_device_bytes,
            Color::Gray,
            false,
        ));
        if rep.kernel_space_valid {
            lines.push(row(
                "space-row-kernel-data-total",
                rep.kernel_data_total_bytes,
                Color::Gray,
                false,
            ));
            lines.push(row(
                "space-row-kernel-data-used",
                rep.kernel_data_used_bytes,
                Color::White,
                false,
            ));
            lines.push(row(
                "space-row-kernel-data-phys",
                rep.kernel_data_physical_used_bytes,
                Color::Gray,
                false,
            ));
            lines.push(row(
                "space-row-kernel-meta-used",
                rep.kernel_metadata_used_bytes,
                Color::Gray,
                false,
            ));
            lines.push(row(
                "space-row-kernel-meta-phys",
                rep.kernel_metadata_physical_bytes,
                Color::Gray,
                false,
            ));
        } else {
            lines.push(Line::from(Span::styled(
                format!("   {}", app.catalog.t("space-kernel-unavailable")),
                Style::default().fg(Color::Yellow),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" {}", app.catalog.t("space-disclaimer")),
            Style::default().fg(Color::DarkGray),
        )));
    } else if let Some(Err(err)) = &state.result {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                " {}",
                app.catalog
                    .t_args("space-err", &[("detail", err.as_str().into())])
            ),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }

    let hint = if state.running {
        app.catalog.t("space-hint-running")
    } else {
        app.catalog.t("space-hint-done")
    };
    let visible_h = popup.height.saturating_sub(2) as usize;
    let max_scroll = lines.len().saturating_sub(visible_h);
    let scroll_y = state.scroll.min(max_scroll) as u16;
    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0))
        .style(Style::default().bg(Color::Black).fg(Color::White))
        .block(
            Block::default()
                .title(format!(" {} ", app.catalog.t("space-title")))
                .title_bottom(format!(" {hint} "))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        );
    frame.render_widget(paragraph, popup);
}

