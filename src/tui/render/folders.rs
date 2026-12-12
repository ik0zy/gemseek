use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use super::{
    ACCENT, BG_SELECTED, BG_TRANSPARENT, BORDER, MUTED, STATUS_ERR, STATUS_OK, TEXT, TEXT_2,
    kind_color, plural, render_action, rounded_block, truncate_chars, truncate_middle, wide_bar,
};
use crate::desktop::{format_bytes, format_eta_long};
use crate::tui::state::{ClickTarget, HitMap, TuiState};
use crate::types::FileKind;

pub(super) fn draw_folders_tab(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    hitmap: &mut HitMap,
) {
    hitmap.folders_area = area;
    let compact_h = area.height <= 21;
    let inner = area.inner(Margin::new(1, 0));
    if inner.width < 24 || inner.height < 8 {
        return;
    }

    let has_progress = state
        .snapshot
        .as_ref()
        .is_some_and(|s| !s.daemon.watch_roots.is_empty());

    let prog_h = if has_progress { 2 } else { 0 };
    let rows = Layout::vertical([
        Constraint::Length(1),      // actions bar
        Constraint::Length(prog_h), // overall progress + ETA
        Constraint::Min(6),         // rounded Watched Folders + Modalities panes
        Constraint::Length(1),      // DB summary
    ])
    .split(inner);

    // Top row: heading left + clean inline actions right
    let hdr_btns_w = 34u16.min(rows[0].width.saturating_sub(14));
    let hdr =
        Layout::horizontal([Constraint::Min(14), Constraint::Length(hdr_btns_w)]).split(rows[0]);
    frame.render_widget(
        Paragraph::new(Span::styled(
            "Folders & Index",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )),
        hdr[0],
    );
    let mut rx = hdr[1].right();
    for (lbl, prim, tgt) in [
        ("Refresh", false, ClickTarget::FolderRefresh),
        ("Rescan", false, ClickTarget::FolderRescan),
        (" + Add Folder ", true, ClickTarget::FolderAdd),
    ] {
        let w = lbl.chars().count() as u16;
        if rx >= hdr[1].x + w {
            rx -= w;
            render_action(frame, Rect::new(rx, hdr[1].y, w, 1), lbl, prim, hitmap, tgt);
            rx = rx.saturating_sub(2);
        }
    }

    let Some(snap) = &state.snapshot else {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "Loading index status…",
                Style::default().fg(MUTED),
            )),
            rows[2],
        );
        return;
    };

    // Overall progress + ETA bar
    if has_progress && rows[1].height >= 2 {
        let p = &snap.progress;
        let scanning = p.limited_by.is_empty();
        let done = !scanning && p.remaining_chunks == 0;
        let bar_col = if scanning {
            MUTED
        } else if done {
            STATUS_OK
        } else {
            ACCENT
        };
        let eta_text = if scanning {
            "Calculating ETA…".to_string()
        } else if done {
            "Up to date".to_string()
        } else {
            format!("Est. ~{} ({})", format_eta_long(p.eta_secs), p.limited_by)
        };
        let eta_w = (eta_text.chars().count() as u16 + 1).min(rows[1].width / 2);
        let top_cols = Layout::horizontal([Constraint::Min(12), Constraint::Length(eta_w)])
            .split(Rect::new(rows[1].x, rows[1].y, rows[1].width, 1));
        let left_summary = if scanning {
            "Scanning watched folders…".to_string()
        } else {
            format!(
                "Overall {:.1}% · {}/{} files · {} left",
                p.percent,
                p.indexed_files,
                p.total_files,
                plural(p.remaining_chunks, "chunk", "chunks")
            )
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(&left_summary, top_cols[0].width as usize),
                Style::default().fg(TEXT_2),
            )),
            top_cols[0],
        );
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(&eta_text, top_cols[1].width as usize),
                Style::default().fg(bar_col).add_modifier(Modifier::BOLD),
            ))
            .alignment(Alignment::Right),
            top_cols[1],
        );
        frame.render_widget(
            Paragraph::new(Span::styled(
                wide_bar(p.percent / 100.0, rows[1].width as usize),
                Style::default().fg(bar_col),
            )),
            Rect::new(rows[1].x, rows[1].y + 1, rows[1].width, 1),
        );
    }

    let (roots_area, stats_area) = if rows[2].width >= 96 {
        let cols = Layout::horizontal([Constraint::Percentage(54), Constraint::Percentage(46)])
            .spacing(1)
            .split(rows[2]);
        (cols[0], cols[1])
    } else {
        let needed_roots_h = ((snap.daemon.watch_roots.len() as u16) * 2 + 2)
            .clamp(4, rows[2].height.saturating_sub(9).max(4));
        let v = Layout::vertical([Constraint::Length(needed_roots_h), Constraint::Min(9)])
            .split(rows[2]);
        (v[0], v[1])
    };

    // Watched Folders pane
    let roots_block = rounded_block("Watched Folders", true);
    let roots_inner = roots_block.inner(roots_area);
    frame.render_widget(roots_block, roots_area);

    if snap.daemon.watch_roots.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No watched folders yet. Press `a` or click + Add Folder.",
                Style::default().fg(MUTED),
            ))
            .wrap(Wrap { trim: false }),
            roots_inner.inner(Margin::new(1, 0)),
        );
    } else {
        let mut y = roots_inner.y;
        let skip = state.folders_scroll as usize;
        for (idx, root) in snap.daemon.watch_roots.iter().enumerate().skip(skip) {
            if y + 2 > roots_inner.bottom() {
                break;
            }
            let sel = idx == state.selected_watch_root;
            let bg = if sel { BG_SELECTED } else { BG_TRANSPARENT };
            let row_rect = Rect::new(roots_inner.x, y, roots_inner.width, 2);
            let rm_w = 8u16;
            let text_w = roots_inner.width.saturating_sub(rm_w + 4);

            let l1 = Line::from(vec![
                Span::styled(
                    if sel { "▎ " } else { "  " },
                    Style::default().fg(ACCENT).bg(bg),
                ),
                Span::styled(
                    truncate_middle(&root.path, text_w as usize),
                    Style::default().fg(TEXT).bg(bg).add_modifier(if sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                ),
            ])
            .style(Style::default().bg(bg));

            let l2 = if let Some(rp) = snap.progress.roots.iter().find(|p| p.path == root.path) {
                let done = rp.remaining_chunks == 0;
                let bar_col = if done { STATUS_OK } else { ACCENT };
                let r_eta = if done {
                    "Up to date".to_string()
                } else {
                    format!("~{} left", format_eta_long(rp.eta_secs))
                };
                let bar_len = if roots_inner.width >= 54 { 12 } else { 8 };
                let info = format!(
                    " {:.1}% · {}/{} files · {r_eta}",
                    rp.percent, rp.indexed_files, rp.total_files
                );
                Line::from(vec![
                    Span::styled("  ", Style::default().bg(bg)),
                    Span::styled(
                        wide_bar(rp.percent / 100.0, bar_len),
                        Style::default().fg(bar_col).bg(bg),
                    ),
                    Span::styled(
                        truncate_chars(
                            &info,
                            roots_inner.width.saturating_sub(bar_len as u16 + 3) as usize,
                        ),
                        Style::default()
                            .fg(if done { STATUS_OK } else { TEXT_2 })
                            .bg(bg),
                    ),
                ])
                .style(Style::default().bg(bg))
            } else {
                Line::from(Span::styled(
                    format!(
                        "  PDF {}p · Audio {}s · Video {}s",
                        root.pdf_pages, root.audio_secs, root.video_secs
                    ),
                    Style::default().fg(MUTED).bg(bg),
                ))
                .style(Style::default().bg(bg))
            };

            frame.render_widget(
                Paragraph::new(vec![l1, l2]).style(Style::default().bg(bg)),
                row_rect,
            );
            hitmap.push(row_rect, ClickTarget::WatchRootRow(idx));

            if roots_inner.width > rm_w + 8 {
                let rm_rect = Rect::new(roots_inner.right() - 7, y, 6, 1);
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "Remove",
                        Style::default()
                            .fg(if sel { STATUS_ERR } else { MUTED })
                            .bg(bg),
                    )),
                    rm_rect,
                );
                hitmap.push(rm_rect, ClickTarget::WatchRootRemove(idx));
            }
            y += if compact_h { 2 } else { 3 };
        }
    }

    // Indexed Corpus pane
    let stats_block = rounded_block("Indexed Corpus", false);
    let stats_inner = stats_block.inner(stats_area);
    frame.render_widget(stats_block, stats_area);

    let total_files: usize = snap.status.files_by_kind.values().sum();
    let total_chunks: usize = snap.status.chunks_by_kind.values().sum();
    let max_chunks = snap
        .status
        .chunks_by_kind
        .values()
        .copied()
        .max()
        .unwrap_or(1)
        .max(1);

    let bar_w = stats_inner.width.saturating_sub(40).clamp(4, 18) as usize;
    let mut lines = Vec::new();
    for kind in FileKind::ALL {
        let f_cnt = snap.status.files_by_kind.get(&kind).copied().unwrap_or(0);
        let c_cnt = snap.status.chunks_by_kind.get(&kind).copied().unwrap_or(0);
        let ratio = if c_cnt == 0 {
            0.0
        } else {
            (c_cnt as f32 / max_chunks as f32).clamp(0.05, 1.0)
        };
        let kcol = if f_cnt > 0 { kind_color(kind) } else { MUTED };
        let f_lbl = if f_cnt == 1 { "file " } else { "files" };
        let c_lbl = if c_cnt == 1 { "chunk " } else { "chunks" };
        lines.push(Line::from(vec![
            Span::styled(" ● ", Style::default().fg(kcol)),
            Span::styled(
                format!("{:<5} ", kind.as_str().to_uppercase()),
                Style::default().fg(if f_cnt > 0 { TEXT } else { MUTED }),
            ),
            Span::styled(
                wide_bar(ratio, bar_w),
                Style::default().fg(if f_cnt > 0 { kcol } else { BORDER }),
            ),
            Span::styled(
                format!("  {:>4} {f_lbl} · {:>6} {c_lbl}", f_cnt, c_cnt),
                Style::default().fg(if f_cnt > 0 { TEXT_2 } else { MUTED }),
            ),
        ]));
    }
    if stats_inner.height >= 9 {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                " Total ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "{} · {} · {} tokens",
                    plural(total_files, "file", "files"),
                    plural(total_chunks, "chunk", "chunks"),
                    snap.status.total_tokens
                ),
                Style::default().fg(TEXT_2),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), stats_inner.inner(Margin::new(1, 0)));

    let db_summary = format!(
        "{} ({}) · {} ({}d) · {} pending",
        snap.status.db_path,
        format_bytes(snap.status.db_size_bytes),
        snap.status.model,
        snap.status.dimensions,
        snap.status.pending_cached_chunks
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(&db_summary, rows[3].width as usize),
            Style::default().fg(MUTED),
        )),
        rows[3],
    );
}
