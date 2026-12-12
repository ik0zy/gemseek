use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use super::{
    ACCENT, ACCENT_SOFT, BG_SELECTED, BG_TRANSPARENT, BORDER, MUTED, TEXT, TEXT_2, kind_color,
    plural, render_action, rounded_block, split_rel, truncate_chars, truncate_middle,
};
use crate::desktop::{format_bytes, format_eta_long, score_label};
use crate::tui::preview::supports_visual_preview;
use crate::tui::state::{ClickTarget, HitMap, TuiState};
use crate::types::{FileKind, SearchMode};

pub(super) fn draw_search_tab(
    frame: &mut Frame,
    area: Rect,
    state: &mut TuiState,
    hitmap: &mut HitMap,
    spin: &str,
) -> Option<(u16, u16)> {
    let sections = Layout::vertical([
        Constraint::Length(3), // rounded search box
        Constraint::Length(1), // airy borderless filter strip
        Constraint::Min(4),    // rounded Results + Preview panes
    ])
    .split(area);

    let narrow = sections[2].width < 88;
    let cursor_pos = draw_search_bar(frame, sections[0], state, hitmap, spin, narrow);
    draw_filter_ribbon(frame, sections[1], state, hitmap);

    let body = sections[2];
    hitmap.split_area = body;

    if state.preview_expanded {
        draw_preview_pane(frame, body, state, hitmap);
    } else if !narrow {
        let left_w = ((body.width as u32 * state.split_percent as u32) / 100)
            .clamp(26, body.width.saturating_sub(34) as u32) as u16;
        let left_rect = Rect::new(body.x, body.y, left_w, body.height);
        let gap_x = body.x + left_w;
        let right_x = gap_x + 1;
        let right_rect = Rect::new(
            right_x,
            body.y,
            body.right().saturating_sub(right_x),
            body.height,
        );

        draw_results_pane(frame, left_rect, state, hitmap);
        draw_preview_pane(frame, right_rect, state, hitmap);

        // 3-column forgiving drag target across the gap between Results & Preview panes
        let drag_hit = Rect::new(
            gap_x.saturating_sub(1),
            body.y,
            3.min(body.right().saturating_sub(gap_x.saturating_sub(1))),
            body.height,
        );
        hitmap.push(drag_hit, ClickTarget::SplitDivider);
    } else {
        draw_results_pane(frame, body, state, hitmap);
    }

    cursor_pos
}

fn draw_search_bar(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    hitmap: &mut HitMap,
    spin: &str,
    narrow: bool,
) -> Option<(u16, u16)> {
    let title = if state.busy {
        format!("{spin} Searching")
    } else {
        "Search".to_string()
    };
    let block = rounded_block(title, true);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 10 || inner.height == 0 {
        return None;
    }

    let mut right_edge = inner.right();
    let search_label = if state.busy {
        format!(" {spin} … ")
    } else if state.mode == SearchMode::Keyword && state.media.is_none() {
        " ↵ Filter ".to_string()
    } else {
        " ↵ Search ".to_string()
    };
    let search_w = search_label.chars().count() as u16;
    if right_edge > inner.x + search_w + 6 {
        let btn = Rect::new(right_edge - search_w, inner.y, search_w, 1);
        render_action(
            frame,
            btn,
            &search_label,
            true,
            hitmap,
            ClickTarget::SemanticSearch,
        );
        right_edge = btn.x.saturating_sub(1);
    }

    if narrow && !state.hits.is_empty() {
        let lbl = if state.preview_expanded {
            "Results"
        } else {
            "Preview"
        };
        let pw = lbl.chars().count() as u16;
        if right_edge > inner.x + pw + 8 {
            let r = Rect::new(right_edge - pw, inner.y, pw, 1);
            render_action(
                frame,
                r,
                lbl,
                state.preview_expanded,
                hitmap,
                ClickTarget::PreviewToggleExpand,
            );
            right_edge = r.x.saturating_sub(1);
        }
    }

    if !state.query.is_empty() && right_edge > inner.x + 8 {
        let clr = Rect::new(right_edge - 2, inner.y, 2, 1);
        render_action(frame, clr, "×", false, hitmap, ClickTarget::ClearSearch);
        right_edge = clr.x.saturating_sub(1);
    }

    if let Some(att) = &state.media {
        let chip = format!(" {} × ", truncate_chars(&att.short_label(), 20));
        let chip_w = chip.chars().count() as u16;
        if right_edge > inner.x + chip_w + 10 {
            let chip_rect = Rect::new(right_edge - chip_w, inner.y, chip_w, 1);
            render_action(
                frame,
                chip_rect,
                &chip,
                true,
                hitmap,
                ClickTarget::ClearMedia,
            );
            right_edge = chip_rect.x.saturating_sub(1);
        }
    }

    frame.render_widget(
        Paragraph::new(Span::styled(
            " ❯ ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Rect::new(inner.x, inner.y, 3, 1),
    );

    let input_x = inner.x + 3;
    let input_w = right_edge.saturating_sub(input_x);
    if input_w == 0 {
        return None;
    }
    let input_rect = Rect::new(input_x, inner.y, input_w, 1);
    hitmap.push(input_rect, ClickTarget::SearchInput);

    if state.query.is_empty() {
        let ph = if input_w >= 54 {
            "Type to filter offline · Enter for Gemini semantic search…"
        } else {
            "Search files, code, lyrics…"
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(ph, input_w as usize),
                Style::default().fg(MUTED),
            )),
            input_rect,
        );
        Some((input_rect.x, input_rect.y))
    } else {
        let (vis, cur_x, _) = state.query.visible_window(input_w as usize);
        frame.render_widget(
            Paragraph::new(Span::styled(vis, Style::default().fg(TEXT))),
            input_rect,
        );
        Some((
            (input_rect.x + cur_x as u16).min(input_rect.right().saturating_sub(1)),
            input_rect.y,
        ))
    }
}

fn compact_kind_label(kind: Option<FileKind>, compact: bool) -> &'static str {
    if !compact {
        return match kind {
            None => "All",
            Some(FileKind::Text) => "Text",
            Some(FileKind::Code) => "Code",
            Some(FileKind::Doc) => "Docs",
            Some(FileKind::Pdf) => "PDF",
            Some(FileKind::Image) => "Images",
            Some(FileKind::Audio) => "Audio",
            Some(FileKind::Video) => "Video",
        };
    }
    match kind {
        None => "All",
        Some(FileKind::Text) => "Txt",
        Some(FileKind::Code) => "Code",
        Some(FileKind::Doc) => "Doc",
        Some(FileKind::Pdf) => "PDF",
        Some(FileKind::Image) => "Img",
        Some(FileKind::Audio) => "Aud",
        Some(FileKind::Video) => "Vid",
    }
}

fn draw_filter_ribbon(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    let compact = area.width < 100;
    let mut right_edge = area.right().saturating_sub(1);

    let media_label = if compact { "+Media" } else { "+ Media" };
    let media_w = media_label.chars().count() as u16;
    if right_edge > area.x + media_w + 10 {
        let r = Rect::new(right_edge - media_w, area.y, media_w, 1);
        let style = if state.media.is_some() {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT_2)
        };
        frame.render_widget(Paragraph::new(media_label).style(style), r);
        hitmap.push(r, ClickTarget::AttachMedia);
        right_edge = r.x.saturating_sub(2);
    }

    let score_s = if state.broad_scores {
        if compact { "All*" } else { "All Scores" }
    } else {
        "Smart"
    };
    let score_w = score_s.chars().count() as u16;
    if right_edge > area.x + score_w + 10 {
        let r = Rect::new(right_edge - score_w, area.y, score_w, 1);
        let style = if state.broad_scores {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        frame.render_widget(Paragraph::new(score_s).style(style), r);
        hitmap.push(r, ClickTarget::BroadScorePill);
        right_edge = r.x.saturating_sub(2);
    }

    let grp_s = if state.chunks_mode { "Chunks" } else { "Files" };
    let grp_w = grp_s.chars().count() as u16;
    if right_edge > area.x + grp_w + 10 {
        let r = Rect::new(right_edge - grp_w, area.y, grp_w, 1);
        let style = if state.chunks_mode {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        frame.render_widget(Paragraph::new(grp_s).style(style), r);
        hitmap.push(r, ClickTarget::ChunksPill);
        right_edge = r.x.saturating_sub(2);
    }

    let mode_s = if compact {
        match state.mode {
            SearchMode::Hybrid => "Hyb",
            SearchMode::Vector => "Vec",
            SearchMode::Keyword => "KW",
        }
    } else {
        match state.mode {
            SearchMode::Hybrid => "Hybrid",
            SearchMode::Vector => "Vector",
            SearchMode::Keyword => "Keyword",
        }
    };
    let mode_w = mode_s.chars().count() as u16;
    if right_edge > area.x + mode_w + 10 {
        let r = Rect::new(right_edge - mode_w, area.y, mode_w, 1);
        frame.render_widget(
            Paragraph::new(mode_s).style(
                Style::default()
                    .fg(ACCENT_SOFT)
                    .add_modifier(Modifier::BOLD),
            ),
            r,
        );
        hitmap.push(r, ClickTarget::ModePill);
        right_edge = r.x.saturating_sub(2);
    }

    // Left: clean borderless text tabs (active = bold underlined sky blue!)
    let mut x = area.x + 1;
    let mut kinds: Vec<Option<FileKind>> = vec![None];
    kinds.extend(FileKind::ALL.into_iter().map(Some));

    for k in kinds {
        let label = compact_kind_label(k, compact);
        let w = label.chars().count() as u16;
        if x + w > right_edge {
            break;
        }
        let r = Rect::new(x, area.y, w, 1);
        let active = state.kind == k;
        let style = if active {
            Style::default()
                .fg(ACCENT)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(MUTED)
        };
        frame.render_widget(Paragraph::new(label).style(style), r);
        hitmap.push(r, ClickTarget::KindPill(k));
        x += w + if compact { 1 } else { 2 };
    }
}

fn draw_results_pane(frame: &mut Frame, area: Rect, state: &mut TuiState, hitmap: &mut HitMap) {
    hitmap.results_area = area;
    let title = if state.hits.is_empty() {
        "Results".to_string()
    } else {
        let tag = if state.is_semantic_current() {
            "semantic"
        } else {
            "offline"
        };
        format!("Results ({} · {tag})", state.hits.len())
    };
    let block = rounded_block(title, !state.dragging_split);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width < 8 {
        return;
    }

    if state.hits.is_empty() {
        let msg = if state.query.is_empty() && state.media.is_none() {
            vec![
                Line::from(Span::styled(
                    "Type to filter locally with zero API calls.",
                    Style::default().fg(TEXT_2),
                )),
                Line::from(Span::styled(
                    "Press Enter for Gemini multimodal semantic search.",
                    Style::default().fg(MUTED),
                )),
            ]
        } else if state.busy {
            vec![Line::from(Span::styled(
                "Querying Gemini embedding space…",
                Style::default().fg(ACCENT),
            ))]
        } else {
            vec![
                Line::from(Span::styled(
                    "No instant keyword matches.",
                    Style::default().fg(TEXT_2),
                )),
                Line::from(Span::styled(
                    "Press Enter for Gemini semantic search.",
                    Style::default().fg(MUTED),
                )),
            ]
        };
        frame.render_widget(
            Paragraph::new(msg).wrap(Wrap { trim: false }),
            inner.inner(Margin::new(1, 1)),
        );
        return;
    }

    let visible = (inner.height as usize / 2).max(1);
    if state.selected < state.results_scroll {
        state.results_scroll = state.selected;
    } else if state.selected >= state.results_scroll + visible {
        state.results_scroll = state.selected + 1 - visible;
    }
    let start = state.results_scroll.min(state.hits.len().saturating_sub(1));
    let max_name_w = inner.width.saturating_sub(6) as usize;

    for (vis_idx, (i, hit)) in state
        .hits
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .enumerate()
    {
        let row_y = inner.y + (vis_idx as u16) * 2;
        if row_y + 1 >= inner.bottom() {
            break;
        }
        let row_rect = Rect::new(inner.x, row_y, inner.width, 2);
        let selected = i == state.selected;
        let bg = if selected {
            BG_SELECTED
        } else {
            BG_TRANSPARENT
        };
        let kcol = kind_color(hit.kind);
        let (basename, parent_dir) = split_rel(&hit.rel_path);

        let name_style = if selected {
            Style::default()
                .fg(TEXT)
                .bg(bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT).bg(bg)
        };
        let line1 = Line::from(vec![
            Span::styled(
                if selected { "▎" } else { " " },
                Style::default().fg(ACCENT).bg(bg),
            ),
            Span::styled(" ● ", Style::default().fg(kcol).bg(bg)),
            Span::styled(truncate_middle(&basename, max_name_w), name_style),
        ])
        .style(Style::default().bg(bg));

        let mut meta_parts = Vec::new();
        if !parent_dir.is_empty() {
            meta_parts.push(parent_dir);
        }
        meta_parts.push(hit.locator.clone());
        meta_parts.push(score_label(hit));
        if hit.matching_chunks > 1 {
            meta_parts.push(format!("{} chunks", hit.matching_chunks));
        }
        let meta = meta_parts.join(" · ");
        let line2 = Line::from(vec![
            Span::styled("    ", Style::default().bg(bg)),
            Span::styled(
                truncate_chars(&meta, max_name_w),
                Style::default()
                    .fg(if selected { TEXT_2 } else { MUTED })
                    .bg(bg),
            ),
        ])
        .style(Style::default().bg(bg));

        frame.render_widget(
            Paragraph::new(vec![line1, line2]).style(Style::default().bg(bg)),
            row_rect,
        );
        hitmap.push(row_rect, ClickTarget::ResultRow(i));
    }
}

fn draw_preview_pane(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    hitmap.preview_area = area;
    let title = match state.selected_hit() {
        Some(h) => {
            let (name, _) = split_rel(&h.rel_path);
            let scroll = if state.text_preview.total_lines > 1 {
                format!(
                    " ({}/{})",
                    (state.preview_scroll as usize + 1).min(state.text_preview.total_lines),
                    state.text_preview.total_lines
                )
            } else {
                String::new()
            };
            format!(
                "{}{scroll}",
                truncate_middle(&name, area.width.saturating_sub(14) as usize)
            )
        }
        None => "Preview".to_string(),
    };
    let block = rounded_block(title, state.preview_expanded);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 10 || inner.height < 4 {
        return;
    }
    let padded = inner.inner(Margin::new(1, 0));
    if padded.width < 8 || padded.height < 4 {
        return;
    }

    let Some(hit) = state.selected_hit() else {
        let mut lines = vec![
            Line::from(Span::styled(
                "Select a result to inspect its content live.",
                Style::default().fg(TEXT_2),
            )),
            Line::from(""),
        ];
        if let Some(snap) = &state.snapshot {
            let total_files: usize = snap.status.files_by_kind.values().sum();
            let total_chunks: usize = snap.status.chunks_by_kind.values().sum();
            lines.push(Line::from(vec![
                Span::styled("Corpus  ", Style::default().fg(MUTED)),
                Span::styled(
                    format!(
                        "{} · {} · {}",
                        plural(total_files, "file", "files"),
                        plural(total_chunks, "chunk", "chunks"),
                        format_bytes(snap.status.db_size_bytes)
                    ),
                    Style::default().fg(TEXT_2),
                ),
            ]));
            if !snap.daemon.watch_roots.is_empty() && !snap.progress.limited_by.is_empty() {
                let p = &snap.progress;
                let eta = if p.remaining_chunks == 0 {
                    "up to date".to_string()
                } else {
                    format!("~{} left ({})", format_eta_long(p.eta_secs), p.limited_by)
                };
                lines.push(Line::from(vec![
                    Span::styled("Index   ", Style::default().fg(MUTED)),
                    Span::styled(
                        format!(
                            "{:.1}% · {}/{} files · {eta}",
                            p.percent, p.indexed_files, p.total_files
                        ),
                        Style::default().fg(ACCENT_SOFT),
                    ),
                ]));
            }
        }
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            padded.inner(Margin::new(0, 1)),
        );
        return;
    };

    let sections = Layout::vertical([
        Constraint::Length(1), // full path
        Constraint::Length(1), // metadata + inline actions
        Constraint::Length(1), // subtle hairline
        Constraint::Min(2),    // visual + text body
    ])
    .split(padded);

    // Row 0: muted full path
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_middle(&hit.path, sections[0].width as usize),
            Style::default().fg(MUTED),
        )),
        sections[0],
    );

    // Row 1: metadata left + crisp clickable inline actions right
    let actions_w = 30u16.min(sections[1].width / 2);
    let r1 =
        Layout::horizontal([Constraint::Min(10), Constraint::Length(actions_w)]).split(sections[1]);

    let mut meta_s = format!(
        "{} · {} · {}",
        hit.kind.as_str().to_uppercase(),
        hit.locator,
        score_label(hit)
    );
    if let Some(sz) = &state.text_preview.file_size {
        meta_s.push_str(&format!(" · {sz}"));
    }
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("● ", Style::default().fg(kind_color(hit.kind))),
            Span::styled(
                truncate_chars(&meta_s, r1[0].width.saturating_sub(2) as usize),
                Style::default().fg(TEXT_2),
            ),
        ])),
        r1[0],
    );

    let mut rx = r1[1].right();
    for (lbl, prim, tgt) in [
        (
            if state.preview_expanded {
                "Split"
            } else {
                "Expand"
            },
            state.preview_expanded,
            ClickTarget::PreviewToggleExpand,
        ),
        ("Copy", false, ClickTarget::PreviewCopyPath),
        ("Folder", false, ClickTarget::PreviewOpenFolder),
        ("▸ Open", true, ClickTarget::PreviewOpenFile),
    ] {
        let w = lbl.chars().count() as u16;
        if rx >= r1[1].x + w {
            rx -= w;
            render_action(frame, Rect::new(rx, r1[1].y, w, 1), lbl, prim, hitmap, tgt);
            rx = rx.saturating_sub(2);
        }
    }

    // Row 2: thin subtle separator
    frame.render_widget(
        Paragraph::new("─".repeat(sections[2].width as usize)).style(Style::default().fg(BORDER)),
        sections[2],
    );

    // Body: crisp half-block visual ONLY for Images & Video frames; clean full-height text for PDFs/code/text!
    let body = sections[3];
    if supports_visual_preview(hit) && body.height >= 7 {
        let visual_rows = if hit.kind == FileKind::Image {
            (body.height.saturating_sub(2)).max(6)
        } else {
            (body.height / 2).clamp(6, 18)
        };
        let vis_cols = body.width.saturating_sub(2).max(8);
        let vis_h = visual_rows.saturating_sub(1).max(4);
        hitmap.preview_visual_size = Some((vis_cols, vis_h));

        let body_split =
            Layout::vertical([Constraint::Length(visual_rows), Constraint::Min(1)]).split(body);

        if let Some(vp) = state.current_visual_preview(hitmap.preview_visual_size) {
            let caption = Line::from(Span::styled(vp.label.clone(), Style::default().fg(MUTED)));
            let mut lines = Vec::with_capacity(vp.lines.len() + 1);
            lines.push(caption);
            lines.extend(vp.lines.iter().cloned());
            frame.render_widget(Paragraph::new(lines), body_split[0]);
        } else if state.visual_loading_key.is_some() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "Rendering image…",
                    Style::default().fg(ACCENT),
                )),
                body_split[0],
            );
        } else {
            draw_preview_text_body(frame, body, state);
            return;
        }

        if body_split[1].height >= 2 {
            draw_preview_text_body(frame, body_split[1], state);
        }
    } else {
        draw_preview_text_body(frame, body, state);
    }
}

fn draw_preview_text_body(frame: &mut Frame, area: Rect, state: &TuiState) {
    let p = Paragraph::new(state.text_preview.lines.clone())
        .scroll((state.preview_scroll, 0))
        .wrap(Wrap { trim: false });
    frame.render_widget(p, area);
}
