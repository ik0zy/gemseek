//! Native Yazi / Television / Helix-inspired Ratatui renderer for `gemseek tui`.
//! Uses `Color::Reset` so it blends seamlessly with the user's native terminal background,
//! smooth `BorderType::Rounded` (`╭─╮╰─╯`) panes, crisp Adwaita Sky Blue accents, subtle
//! per-modality colors, and full mouse click / wheel / drag hit-testing via [`HitMap`].

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::desktop::{
    AppTab, format_bytes, format_eta, format_eta_long, format_relative_age, key_source_label,
    score_label,
};
use crate::tui::input::TextInput;
use crate::tui::preview::supports_visual_preview;
use crate::tui::state::{ClickTarget, HitMap, Modal, PathPickerKind, SettingsField, TuiState};
use crate::types::{FileKind, SearchMode};

// Native-harmonized Adwaita Blue / modern terminal palette (transparent `Color::Reset` canvas!)
const BG_TRANSPARENT: Color = Color::Reset;
const BG_SELECTED: Color = Color::Rgb(0x22, 0x32, 0x48);
const BG_FIELD: Color = Color::Rgb(0x22, 0x25, 0x2C);
const BG_MODAL: Color = Color::Rgb(0x1E, 0x20, 0x26);
const BORDER: Color = Color::Rgb(0x42, 0x48, 0x54);
const ACCENT: Color = Color::Rgb(0x62, 0xA0, 0xEA);
const ACCENT_SOFT: Color = Color::Rgb(0x99, 0xC1, 0xF1);
const TEXT: Color = Color::Reset;
const TEXT_2: Color = Color::Rgb(0xAB, 0xB2, 0xBF);
const MUTED: Color = Color::Rgb(0x6B, 0x73, 0x82);
const STATUS_OK: Color = Color::Rgb(0x57, 0xE3, 0x89);
const STATUS_WARN: Color = Color::Rgb(0xF5, 0xC2, 0x11);
const STATUS_ERR: Color = Color::Rgb(0xF6, 0x61, 0x51);

fn kind_color(kind: FileKind) -> Color {
    match kind {
        FileKind::Code => Color::Rgb(0x78, 0xAE, 0xED),
        FileKind::Doc => Color::Rgb(0x99, 0xC1, 0xF1),
        FileKind::Pdf => Color::Rgb(0xF6, 0x61, 0x51),
        FileKind::Image => Color::Rgb(0xDC, 0x8A, 0xDD),
        FileKind::Audio => Color::Rgb(0x57, 0xE3, 0x89),
        FileKind::Video => Color::Rgb(0xFF, 0xA3, 0x48),
        FileKind::Text => Color::Rgb(0x9A, 0x99, 0xA6),
    }
}

/// Context passed into each frame draw.
pub struct RenderCtx<'a> {
    pub spin: &'a str,
    pub db_path: &'a Path,
    pub config_path: &'a Path,
}

/// Renders the entire workspace and updates `hitmap` with clickable/scrollable regions.
pub fn draw(frame: &mut Frame, state: &mut TuiState, hitmap: &mut HitMap, ctx: &RenderCtx<'_>) {
    hitmap.clear();
    let area = frame.area();

    let rows = Layout::vertical([
        Constraint::Length(1), // clean single-line header bar
        Constraint::Min(6),    // active tab body
        Constraint::Length(1), // quiet single-line footer bar
    ])
    .split(area);

    draw_top_bar(frame, rows[0], state, hitmap);

    let mut cursor_pos: Option<(u16, u16)> = None;
    match state.tab {
        AppTab::Search => cursor_pos = draw_search_tab(frame, rows[1], state, hitmap, ctx.spin),
        AppTab::Folders => draw_folders_tab(frame, rows[1], state, hitmap),
        AppTab::Daemon => draw_daemon_tab(frame, rows[1], state, hitmap),
        AppTab::Settings => cursor_pos = draw_settings_tab(frame, rows[1], state, hitmap, ctx),
    }

    draw_footer(frame, rows[2], state);

    if state.modal.is_some() {
        hitmap.push(area, ClickTarget::ModalBackdrop);
        cursor_pos = draw_modal(frame, area, state, hitmap);
    }

    if let Some((cx, cy)) = cursor_pos {
        frame.set_cursor_position((cx, cy));
    }
}

fn rounded_block(title: impl Into<String>, focused: bool) -> Block<'static> {
    let border_col = if focused { ACCENT } else { BORDER };
    let title_col = if focused { ACCENT_SOFT } else { MUTED };
    Block::default()
        .title(Span::styled(
            format!(" {} ", title.into()),
            Style::default()
                .fg(title_col)
                .add_modifier(if focused { Modifier::BOLD } else { Modifier::empty() }),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_col))
}

fn daemon_dot_color(running: bool, state: &str) -> Color {
    if !running {
        return MUTED;
    }
    if state.starts_with("paused") {
        STATUS_WARN
    } else if state == "error" || state == "stopped_unexpectedly" {
        STATUS_ERR
    } else {
        STATUS_OK
    }
}

/// Renders a crisp, clean typographic button (NO clunky solid grey DOS blocks!).
fn render_action(
    frame: &mut Frame,
    rect: Rect,
    label: &str,
    primary: bool,
    hitmap: &mut HitMap,
    target: ClickTarget,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let style = if primary {
        Style::default()
            .fg(ACCENT)
            .bg(BG_SELECTED)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(TEXT_2).bg(BG_TRANSPARENT)
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(label.to_string(), style)))
            .alignment(Alignment::Center),
        rect,
    );
    hitmap.push(rect, target);
}

fn draw_top_bar(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    let mut x = area.x + 1;
    let show_brand = area.width >= 74;
    let brand_w = if show_brand { 10u16 } else { 2u16 };
    if x + brand_w <= area.right() {
        let spans = if show_brand {
            vec![
                Span::styled("◆ ", Style::default().fg(ACCENT)),
                Span::styled(
                    "gemseek",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ),
            ]
        } else {
            vec![Span::styled("◆ ", Style::default().fg(ACCENT))]
        };
        frame.render_widget(Paragraph::new(Line::from(spans)), Rect::new(x, area.y, brand_w, 1));
        x += brand_w + 2;
    }

    // Quiet right actions: `?` and `×`
    let quit_rect = Rect::new(area.right().saturating_sub(3), area.y, 2, 1);
    let help_rect = Rect::new(quit_rect.x.saturating_sub(3), area.y, 2, 1);
    render_action(frame, help_rect, "?", false, hitmap, ClickTarget::ToggleHelp);
    render_action(frame, quit_rect, "×", false, hitmap, ClickTarget::Quit);

    // Clean typographic tabs (underlined + bold sky blue when active, quiet muted otherwise)
    for (idx, tab) in AppTab::ALL.into_iter().enumerate() {
        let active = state.tab == tab;
        let label = format!("{} {}", idx + 1, tab.label());
        let w = label.chars().count() as u16;
        if x + w + 2 > help_rect.x {
            break;
        }
        let rect = Rect::new(x, area.y, w, 1);
        let style = if active {
            Style::default()
                .fg(ACCENT)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(MUTED)
        };
        frame.render_widget(Paragraph::new(label).style(style), rect);
        hitmap.push(rect, ClickTarget::Tab(tab));
        x += w + 2;
    }

    // Right-aligned live daemon indicator (adapts smoothly to width)
    let status_right = help_rect.x.saturating_sub(2);
    let avail = status_right.saturating_sub(x);
    if avail >= 3 {
        let (dot_col, full, medium) = match &state.snapshot {
            Some(snap) => {
                let d = &snap.daemon;
                let st = if d.running {
                    d.state.as_str()
                } else {
                    "stopped"
                };
                (
                    daemon_dot_color(d.running, &d.state),
                    format!("{st} · {}/{} RPD", d.daily_calls_count, d.rpd_limit),
                    format!("{}/{} RPD", d.daily_calls_count, d.rpd_limit),
                )
            }
            None => (MUTED, "offline".to_string(), "offline".to_string()),
        };

        let text = if avail as usize >= full.chars().count() + 3 {
            full
        } else if avail as usize >= medium.chars().count() + 3 {
            medium
        } else {
            String::new()
        };
        let mut spans = vec![Span::styled("●", Style::default().fg(dot_col))];
        if !text.is_empty() {
            spans.push(Span::styled(format!(" {text}"), Style::default().fg(MUTED)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).alignment(Alignment::Right),
            Rect::new(x, area.y, avail, 1),
        );
    }
}

fn draw_search_tab(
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
        render_action(frame, btn, &search_label, true, hitmap, ClickTarget::SemanticSearch);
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
            render_action(frame, chip_rect, &chip, true, hitmap, ClickTarget::ClearMedia);
            right_edge = chip_rect.x.saturating_sub(1);
        }
    }

    frame.render_widget(
        Paragraph::new(Span::styled(" ❯ ", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))),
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
        frame.render_widget(Paragraph::new(Span::styled(vis, Style::default().fg(TEXT))), input_rect);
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
            Paragraph::new(mode_s).style(Style::default().fg(ACCENT_SOFT).add_modifier(Modifier::BOLD)),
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
                Line::from(Span::styled("No instant keyword matches.", Style::default().fg(TEXT_2))),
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
        let bg = if selected { BG_SELECTED } else { BG_TRANSPARENT };
        let kcol = kind_color(hit.kind);
        let (basename, parent_dir) = split_rel(&hit.rel_path);

        let name_style = if selected {
            Style::default().fg(TEXT).bg(bg).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT).bg(bg)
        };
        let line1 = Line::from(vec![
            Span::styled(if selected { "▎" } else { " " }, Style::default().fg(ACCENT).bg(bg)),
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
                Style::default().fg(if selected { TEXT_2 } else { MUTED }).bg(bg),
            ),
        ])
        .style(Style::default().bg(bg));

        frame.render_widget(Paragraph::new(vec![line1, line2]).style(Style::default().bg(bg)), row_rect);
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
            format!("{}{scroll}", truncate_middle(&name, area.width.saturating_sub(14) as usize))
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
                        format!("{:.1}% · {}/{} files · {eta}", p.percent, p.indexed_files, p.total_files),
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
    let r1 = Layout::horizontal([Constraint::Min(10), Constraint::Length(actions_w)]).split(sections[1]);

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
            if state.preview_expanded { "Split" } else { "Expand" },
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

        let body_split = Layout::vertical([
            Constraint::Length(visual_rows),
            Constraint::Min(1),
        ])
        .split(body);

        if let Some(vp) = state.current_visual_preview(hitmap.preview_visual_size) {
            let caption = Line::from(Span::styled(vp.label.clone(), Style::default().fg(MUTED)));
            let mut lines = Vec::with_capacity(vp.lines.len() + 1);
            lines.push(caption);
            lines.extend(vp.lines.iter().cloned());
            frame.render_widget(Paragraph::new(lines), body_split[0]);
        } else if state.visual_loading_key.is_some() {
            frame.render_widget(
                Paragraph::new(Span::styled("Rendering image…", Style::default().fg(ACCENT))),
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

fn draw_folders_tab(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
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
    let hdr = Layout::horizontal([Constraint::Min(14), Constraint::Length(hdr_btns_w)]).split(rows[0]);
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
            Paragraph::new(Span::styled("Loading index status…", Style::default().fg(MUTED))),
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
                Span::styled(if sel { "▎ " } else { "  " }, Style::default().fg(ACCENT).bg(bg)),
                Span::styled(
                    truncate_middle(&root.path, text_w as usize),
                    Style::default()
                        .fg(TEXT)
                        .bg(bg)
                        .add_modifier(if sel { Modifier::BOLD } else { Modifier::empty() }),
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
                        Style::default().fg(if done { STATUS_OK } else { TEXT_2 }).bg(bg),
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

            frame.render_widget(Paragraph::new(vec![l1, l2]).style(Style::default().bg(bg)), row_rect);
            hitmap.push(row_rect, ClickTarget::WatchRootRow(idx));

            if roots_inner.width > rm_w + 8 {
                let rm_rect = Rect::new(roots_inner.right() - 7, y, 6, 1);
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "Remove",
                        Style::default().fg(if sel { STATUS_ERR } else { MUTED }).bg(bg),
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
            Span::styled(" Total ", Style::default().fg(TEXT).add_modifier(Modifier::BOLD)),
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

fn draw_daemon_tab(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    let inner = area.inner(Margin::new(1, 0));
    if inner.width < 24 || inner.height < 10 {
        return;
    }

    let Some(snap) = &state.snapshot else {
        frame.render_widget(
            Paragraph::new(Span::styled("Loading daemon status…", Style::default().fg(MUTED))),
            inner,
        );
        return;
    };
    let d = &snap.daemon;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.as_secs() as i64)
        .unwrap_or(0);
    let active_pause = d.resume_at.filter(|r| *r > now);
    let has_err = d.last_error.as_ref().is_some_and(|e| !e.trim().is_empty());
    let has_folder_prog = !d.watch_roots.is_empty();

    let mut content_lines = 3u16;
    if has_folder_prog {
        content_lines += 2;
    }
    if d.current_file.is_some() {
        content_lines += 2;
    }
    if active_pause.is_some() {
        content_lines += 1;
    }
    if has_err {
        content_lines += 1;
    }
    let metrics_h = (content_lines + 2).min(inner.height.saturating_sub(6));

    let rows = Layout::vertical([
        Constraint::Length(2),         // header + buttons
        Constraint::Length(metrics_h), // progress & quota pane
        Constraint::Min(5),            // live logs pane
    ])
    .split(inner);

    let svc_lbl = if inner.width < 92 {
        if snap.systemd_installed { "Uninst Svc" } else { "Inst Svc" }
    } else if snap.systemd_installed {
        "Uninstall Service"
    } else {
        "Install Service"
    };
    let start_lbl = if d.running { " ↻ Restart " } else { " ▸ Start " };
    let btns_total_w = (start_lbl.chars().count() + 4 + svc_lbl.chars().count() + 7 + 6) as u16;
    let hdr_top = Rect::new(rows[0].x, rows[0].y, rows[0].width, 1);
    let hdr_sub = Rect::new(rows[0].x, rows[0].y + 1, rows[0].width, 1);
    let top_cols = Layout::horizontal([
        Constraint::Min(14),
        Constraint::Length(btns_total_w.min(rows[0].width.saturating_sub(14))),
    ])
    .split(hdr_top);

    let dot_col = daemon_dot_color(d.running, &d.state);
    let run_label = if d.running {
        format!("{} (pid {})", d.state, d.pid.unwrap_or(0))
    } else {
        d.state.clone()
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("● ", Style::default().fg(dot_col)),
            Span::styled(
                truncate_chars(
                    &format!("Daemon · {run_label}"),
                    top_cols[0].width.saturating_sub(2) as usize,
                ),
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
        ])),
        top_cols[0],
    );

    let scan_part = d
        .last_scan_at
        .map(|ts| format!(" · last scan {}", format_relative_age(ts)))
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(
                &format!(
                    "{} RPM · {} TPM · {} RPD · {}s · conc {}{scan_part}",
                    d.rpm_limit, d.tpm_limit, d.rpd_limit, d.interval_secs, d.concurrency
                ),
                hdr_sub.width as usize,
            ),
            Style::default().fg(MUTED),
        )),
        hdr_sub,
    );

    let mut rx = top_cols[1].right();
    for (lbl, prim, tgt) in [
        ("Refresh", false, ClickTarget::DaemonRefresh),
        (svc_lbl, false, ClickTarget::DaemonToggleService),
        ("Stop", false, ClickTarget::DaemonStop),
        (start_lbl, true, ClickTarget::DaemonStartRestart),
    ] {
        let w = lbl.chars().count() as u16;
        if rx >= top_cols[1].x + w {
            rx -= w;
            render_action(frame, Rect::new(rx, top_cols[1].y, w, 1), lbl, prim, hitmap, tgt);
            rx = rx.saturating_sub(2);
        }
    }

    // Quota & Progress pane
    let card = rounded_block("Quota & Progress", true);
    let m_inner = card.inner(rows[1]);
    frame.render_widget(card, rows[1]);

    let rpd_ratio = if d.rpd_limit > 0 {
        (d.daily_calls_count as f32 / d.rpd_limit as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let max_line_w = m_inner.width.saturating_sub(2) as usize;
    let bar_w = m_inner.width.saturating_sub(2).max(10) as usize;
    let rpd_col = if rpd_ratio >= 0.92 { STATUS_WARN } else { ACCENT };
    let rpd_left = format!(
        " Daily API ({} PT): {}/{} ({:.0}%)",
        d.daily_calls_date,
        d.daily_calls_count,
        d.rpd_limit,
        rpd_ratio * 100.0
    );
    let rpd_right = format!(
        " · {} tokens · {} pending",
        snap.status.total_tokens, d.pending_cached_chunks
    );
    let mut m_lines = vec![
        Line::from(vec![
            Span::styled(rpd_left.clone(), Style::default().fg(TEXT)),
            Span::styled(
                truncate_chars(&rpd_right, max_line_w.saturating_sub(rpd_left.chars().count())),
                Style::default().fg(MUTED),
            ),
        ]),
        Line::from(Span::styled(
            format!(" {}", wide_bar(rpd_ratio, bar_w)),
            Style::default().fg(rpd_col),
        )),
    ];

    if has_folder_prog {
        let p = &snap.progress;
        let scanning = p.limited_by.is_empty();
        let done = !scanning && p.remaining_chunks == 0;
        let col = if scanning {
            MUTED
        } else if done {
            STATUS_OK
        } else {
            ACCENT
        };
        let eta_s = if scanning {
            "Scanning…".to_string()
        } else if done {
            "Up to date".to_string()
        } else {
            format!("Est. ~{} ({})", format_eta_long(p.eta_secs), p.limited_by)
        };
        let left = if scanning {
            " All Folders: scanning watched roots… ".to_string()
        } else {
            format!(
                " All Folders: {:.1}% ({}/{} files · {} left) · ",
                p.percent,
                p.indexed_files,
                p.total_files,
                plural(p.remaining_chunks, "chunk", "chunks")
            )
        };
        m_lines.push(Line::from(vec![
            Span::styled(
                truncate_chars(&left, max_line_w.saturating_sub(eta_s.chars().count())),
                Style::default().fg(TEXT),
            ),
            Span::styled(eta_s, Style::default().fg(col).add_modifier(Modifier::BOLD)),
        ]));
        m_lines.push(Line::from(Span::styled(
            format!(" {}", wide_bar(p.percent / 100.0, bar_w)),
            Style::default().fg(col),
        )));
    }

    if let Some(file) = &d.current_file {
        let cur = d.current_chunk.unwrap_or(0);
        let tot = d.current_file_chunks.unwrap_or(0);
        let ratio = if tot > 0 {
            (cur as f32 / tot as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let chunks_s = format!(" ({cur}/{tot} chunks)");
        let file_w = max_line_w.saturating_sub(10 + chunks_s.chars().count());
        m_lines.push(Line::from(vec![
            Span::styled(" Current: ", Style::default().fg(MUTED)),
            Span::styled(truncate_middle(file, file_w), Style::default().fg(TEXT_2)),
            Span::styled(chunks_s, Style::default().fg(STATUS_OK)),
        ]));
        m_lines.push(Line::from(Span::styled(
            format!(" {}", wide_bar(ratio, bar_w)),
            Style::default().fg(STATUS_OK),
        )));
    }

    if let Some(resume_at) = active_pause {
        let eta = format_eta(resume_at - now);
        let reason = d.pause_reason.as_deref().unwrap_or("rate limit");
        m_lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" Resumes in {eta} — {reason}"), max_line_w),
            Style::default().fg(STATUS_WARN),
        )));
    }

    if let Some(err) = d.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
        m_lines.push(Line::from(Span::styled(
            truncate_chars(&format!(" Last error: {err}"), max_line_w),
            Style::default().fg(STATUS_ERR),
        )));
    }

    let sess = format!(
        " Session: {} files · {} embedded · {} reused · {} calls · {} tokens",
        d.session_files_indexed,
        d.session_chunks_embedded,
        d.session_chunks_reused,
        d.session_api_calls,
        d.session_tokens
    );
    m_lines.push(Line::from(Span::styled(
        truncate_chars(&sess, max_line_w),
        Style::default().fg(MUTED),
    )));

    frame.render_widget(Paragraph::new(m_lines), m_inner);

    // Logs pane
    let log_title = if rows[2].width >= 74 {
        "Daemon Logs (auto-refresh 2.5s · scroll wheel)"
    } else {
        "Daemon Logs"
    };
    let logs_block = rounded_block(log_title, false);
    let logs_inner = logs_block.inner(rows[2]);
    frame.render_widget(logs_block, rows[2]);
    hitmap.logs_area = logs_inner;

    let follow_lbl = if state.logs_follow {
        " Follow: ON "
    } else {
        " Follow: OFF "
    };
    let fw = follow_lbl.chars().count() as u16;
    if rows[2].width > fw + 18 {
        render_action(
            frame,
            Rect::new(rows[2].right() - fw - 2, rows[2].y, fw, 1),
            follow_lbl,
            state.logs_follow,
            hitmap,
            ClickTarget::DaemonToggleFollow,
        );
    }

    if snap.log_lines.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled("No daemon logs yet.", Style::default().fg(MUTED))),
            logs_inner.inner(Margin::new(1, 0)),
        );
    } else {
        let log_w = logs_inner.width.saturating_sub(2) as usize;
        let styled_logs: Vec<Line> = snap
            .log_lines
            .iter()
            .map(|l| {
                let col = if l.contains("ERROR") || l.contains("failed") || l.contains("error:") {
                    STATUS_ERR
                } else if l.contains("paused") || l.contains("WARN") || l.contains("quota") {
                    STATUS_WARN
                } else if l.contains("indexed") || l.contains("resumed") {
                    STATUS_OK
                } else {
                    TEXT_2
                };
                Line::from(Span::styled(truncate_chars(l, log_w), Style::default().fg(col)))
            })
            .collect();
        let visible_h = logs_inner.height.max(1) as usize;
        let scroll_y = if state.logs_follow {
            styled_logs.len().saturating_sub(visible_h) as u16
        } else {
            state
                .logs_scroll
                .min(styled_logs.len().saturating_sub(visible_h) as u16)
        };
        frame.render_widget(
            Paragraph::new(styled_logs).scroll((scroll_y, 0)),
            logs_inner.inner(Margin::new(1, 0)),
        );
    }
}

fn draw_inline_field(
    frame: &mut Frame,
    rect: Rect,
    input: &TextInput,
    placeholder: &str,
    focused: bool,
    hitmap: &mut HitMap,
    target: ClickTarget,
) -> Option<(u16, u16)> {
    if rect.width < 4 || rect.height == 0 {
        return None;
    }
    let bg = if focused { BG_SELECTED } else { BG_FIELD };
    let bar_fg = if focused { ACCENT } else { BORDER };
    hitmap.push(rect, target);

    let text_w = rect.width.saturating_sub(3) as usize;
    let (content, fg, cur_col) = if input.is_empty() {
        (truncate_chars(placeholder, text_w), MUTED, 0)
    } else {
        let (vis, cur_x, _) = input.visible_window(text_w);
        (vis, TEXT, cur_x)
    };
    let pad = text_w.saturating_sub(content.chars().count());
    let line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(bar_fg).bg(bg)),
        Span::styled(content, Style::default().fg(fg).bg(bg)),
        Span::styled(" ".repeat(pad + 1), Style::default().bg(bg)),
    ]);
    frame.render_widget(Paragraph::new(line).style(Style::default().bg(bg)), rect);

    focused.then_some((
        (rect.x + 2 + cur_col as u16).min(rect.right().saturating_sub(1)),
        rect.y,
    ))
}

fn draw_settings_tab(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    hitmap: &mut HitMap,
    ctx: &RenderCtx<'_>,
) -> Option<(u16, u16)> {
    let compact_h = area.height <= 21;
    let inner = area.inner(Margin::new(1, 0));
    if inner.width < 32 || inner.height < 16 {
        return None;
    }

    let rows = Layout::vertical([
        Constraint::Length(1), // heading
        Constraint::Length(5), // API Key pane
        Constraint::Length(6), // Pacing pane
        Constraint::Min(4),    // Environment pane
    ])
    .spacing(if compact_h { 0 } else { 1 })
    .split(inner);

    let hdr = Layout::horizontal([Constraint::Min(22), Constraint::Length(34)]).split(rows[0]);
    frame.render_widget(
        Paragraph::new(Span::styled(
            "Settings & Credentials",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )),
        hdr[0],
    );
    if rows[0].width >= 60 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "Click or Tab fields · Enter saves",
                Style::default().fg(MUTED),
            ))
            .alignment(Alignment::Right),
            hdr[1],
        );
    }

    let (key_status, tools) = match &state.snapshot {
        Some(s) => {
            let k = match &s.status.api_key_masked {
                Some(m) => format!("{m} ({})", key_source_label(s.status.api_key_source)),
                None => "Not configured".into(),
            };
            (k, s.status.detected_tools.clone())
        }
        None => ("Unknown".into(), Vec::new()),
    };

    let mut cursor_pos: Option<(u16, u16)> = None;

    // 1. Gemini API Key pane
    let key_focused = state.settings_field == SettingsField::ApiKey;
    let key_card = rounded_block("GEMINI API KEY", key_focused);
    let ki = key_card.inner(rows[1]).inner(Margin::new(1, 0));
    frame.render_widget(key_card, rows[1]);

    if ki.height >= 3 {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Active key: ", Style::default().fg(MUTED)),
                Span::styled(
                    truncate_chars(&key_status, ki.width.saturating_sub(12) as usize),
                    Style::default().fg(TEXT),
                ),
            ])),
            Rect::new(ki.x, ki.y, ki.width, 1),
        );

        let btn_clear_w = 5u16;
        let btn_save_w = 10u16;
        let btn_eye_w = 4u16;
        let inp_w = ki
            .width
            .saturating_sub(btn_clear_w + btn_save_w + btn_eye_w + 5)
            .max(12);
        let inp_rect = Rect::new(ki.x, ki.y + 1, inp_w, 1);
        if let Some(pos) = draw_inline_field(
            frame,
            inp_rect,
            &state.api_key_input,
            "Paste Gemini API key…",
            key_focused,
            hitmap,
            ClickTarget::SettingsField(SettingsField::ApiKey),
        ) {
            cursor_pos = Some(pos);
        }

        let mut bx = inp_rect.right() + 2;
        let eye_lbl = if state.api_key_input.is_masked_hidden() {
            "Show"
        } else {
            "Hide"
        };
        if bx + btn_eye_w <= ki.right() {
            render_action(
                frame,
                Rect::new(bx, ki.y + 1, btn_eye_w, 1),
                eye_lbl,
                false,
                hitmap,
                ClickTarget::SettingsToggleReveal,
            );
            bx += btn_eye_w + 2;
        }
        if bx + btn_save_w <= ki.right() {
            render_action(
                frame,
                Rect::new(bx, ki.y + 1, btn_save_w, 1),
                " Save Key ",
                true,
                hitmap,
                ClickTarget::SettingsSaveKey,
            );
            bx += btn_save_w + 2;
        }
        if bx + btn_clear_w <= ki.right() {
            render_action(
                frame,
                Rect::new(bx, ki.y + 1, btn_clear_w, 1),
                "Clear",
                false,
                hitmap,
                ClickTarget::SettingsClearKey,
            );
        }

        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(
                    &format!("Stored with 0600 permissions at {}", ctx.config_path.display()),
                    ki.width as usize,
                ),
                Style::default().fg(MUTED),
            )),
            Rect::new(ki.x, ki.y + 2, ki.width, 1),
        );
    }

    // 2. Daemon Pacing pane
    let pace_focused = !key_focused;
    let pace_card = rounded_block("DAEMON PACING (0 = UNLIMITED)", pace_focused);
    let pi = pace_card.inner(rows[2]).inner(Margin::new(1, 0));
    frame.render_widget(pace_card, rows[2]);

    let unlim_w = 11u16;
    let free_w = 11u16;
    if rows[2].width > unlim_w + free_w + 34 {
        let u_rect = Rect::new(rows[2].right() - unlim_w - 2, rows[2].y, unlim_w, 1);
        let f_rect = Rect::new(u_rect.x - free_w - 1, rows[2].y, free_w, 1);
        render_action(frame, f_rect, " Free Tier ", false, hitmap, ClickTarget::SettingsPresetFree);
        render_action(
            frame,
            u_rect,
            " Unlimited ",
            false,
            hitmap,
            ClickTarget::SettingsPresetUnlimited,
        );
    }

    if pi.height >= 4 {
        let top_cols = Layout::horizontal([
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
        ])
        .spacing(2)
        .split(Rect::new(pi.x, pi.y, pi.width, 2));

        for (col_r, lbl, inp, field) in [
            (top_cols[0], "RPM Limit", &state.rpm_input, SettingsField::Rpm),
            (top_cols[1], "TPM Limit", &state.tpm_input, SettingsField::Tpm),
            (top_cols[2], "Daily RPD Limit", &state.rpd_input, SettingsField::Rpd),
        ] {
            frame.render_widget(
                Paragraph::new(Span::styled(lbl, Style::default().fg(TEXT_2))),
                Rect::new(col_r.x, col_r.y, col_r.width, 1),
            );
            if let Some(pos) = draw_inline_field(
                frame,
                Rect::new(col_r.x, col_r.y + 1, col_r.width, 1),
                inp,
                "0",
                state.settings_field == field,
                hitmap,
                ClickTarget::SettingsField(field),
            ) {
                cursor_pos = Some(pos);
            }
        }

        let bot_cols = Layout::horizontal([
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
        ])
        .spacing(2)
        .split(Rect::new(pi.x, pi.y + 2, pi.width, 2));

        for (col_r, lbl, inp, field) in [
            (
                bot_cols[0],
                "Rescan Interval (s)",
                &state.interval_input,
                SettingsField::Interval,
            ),
            (
                bot_cols[1],
                "Concurrency (1..32)",
                &state.concurrency_input,
                SettingsField::Concurrency,
            ),
        ] {
            frame.render_widget(
                Paragraph::new(Span::styled(lbl, Style::default().fg(TEXT_2))),
                Rect::new(col_r.x, col_r.y, col_r.width, 1),
            );
            if let Some(pos) = draw_inline_field(
                frame,
                Rect::new(col_r.x, col_r.y + 1, col_r.width, 1),
                inp,
                "0",
                state.settings_field == field,
                hitmap,
                ClickTarget::SettingsField(field),
            ) {
                cursor_pos = Some(pos);
            }
        }

        let save_w = 14u16.min(bot_cols[2].width);
        let save_rect = Rect::new(bot_cols[2].x, bot_cols[2].y + 1, save_w, 1);
        render_action(
            frame,
            save_rect,
            " Save & Apply ",
            true,
            hitmap,
            ClickTarget::SettingsSavePacing,
        );
    }

    // 3. Environment & Tools pane
    let env_card = rounded_block("ENVIRONMENT & TOOLS", false);
    let ei = env_card.inner(rows[3]).inner(Margin::new(1, 0));
    frame.render_widget(env_card, rows[3]);

    let mut tool_spans = vec![Span::styled("Tools: ", Style::default().fg(MUTED))];
    for known in ["ffmpeg", "ffprobe", "soffice", "magick", "heif-convert"] {
        let present = tools.iter().any(|t| t == known);
        tool_spans.push(Span::styled(
            if present { "● " } else { "○ " },
            Style::default().fg(if present { STATUS_OK } else { MUTED }),
        ));
        tool_spans.push(Span::styled(
            format!("{known}  "),
            Style::default().fg(if present { TEXT_2 } else { MUTED }),
        ));
    }

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(tool_spans),
            Line::from(vec![
                Span::styled("Index DB: ", Style::default().fg(MUTED)),
                Span::styled(
                    truncate_middle(&ctx.db_path.display().to_string(), ei.width.saturating_sub(11) as usize),
                    Style::default().fg(TEXT_2),
                ),
            ]),
        ]),
        ei,
    );

    cursor_pos
}

fn draw_modal(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    hitmap: &mut HitMap,
) -> Option<(u16, u16)> {
    match &state.modal {
        Some(Modal::Help) => {
            let popup = centered_rect(area, 76, 17);
            frame.render_widget(Clear, popup);
            hitmap.push(popup, ClickTarget::ModalSurface);
            let blk = Block::default()
                .title(Span::styled(
                    " Keyboard & Mouse Controls ",
                    Style::default().fg(ACCENT_SOFT).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT))
                .style(Style::default().bg(BG_MODAL));
            let inner = blk.inner(popup);
            frame.render_widget(blk, popup);

            let close_rect = Rect::new(popup.right().saturating_sub(9), popup.y, 7, 1);
            render_action(frame, close_rect, " Close ", true, hitmap, ClickTarget::ModalCancel);

            let cols = Layout::horizontal([Constraint::Percentage(52), Constraint::Percentage(48)])
                .spacing(1)
                .split(inner.inner(Margin::new(1, 0)));

            let row = |k: &'static str, d: &'static str| {
                Line::from(vec![
                    Span::styled(format!("{k:<12} "), Style::default().fg(ACCENT).bg(BG_MODAL)),
                    Span::styled(d, Style::default().fg(TEXT_2).bg(BG_MODAL)),
                ])
            };
            let kb_lines = vec![
                Line::from(Span::styled(
                    "KEYBOARD",
                    Style::default()
                        .fg(TEXT)
                        .bg(BG_MODAL)
                        .add_modifier(Modifier::BOLD),
                )),
                row("Alt+1..4", "Switch workspace tabs"),
                row("Enter", "Gemini search / Open"),
                row("↑ / ↓", "Move selection"),
                row("PgUp / Dn", "Scroll preview / logs"),
                row("Tab / S-Tab", "Cycle file modality"),
                row("Ctrl+T", "Hybrid / Vector / KW"),
                row("Ctrl+G", "Files / Chunks view"),
                row("Ctrl+B", "Smart / All scores"),
                row("Ctrl+F", "Attach media query"),
                row("Ctrl+E", "Expand / split preview"),
                row("Ctrl+O / ^Y", "Open folder / Copy"),
                row("^Q / Esc", "Quit / Close modal"),
            ];
            let mouse_lines = vec![
                Line::from(Span::styled(
                    "MOUSE",
                    Style::default()
                        .fg(TEXT)
                        .bg(BG_MODAL)
                        .add_modifier(Modifier::BOLD),
                )),
                row("Click tab", "Switch workspace views"),
                row("Click pills", "Filter kind/mode/score"),
                row("Click row", "Select & preview"),
                row("Double-clk", "Open file (xdg-open)"),
                row("Wheel", "Scroll under cursor"),
                row("Drag gap", "Resize split panes"),
                row("Click field", "Focus & place cursor"),
                row("Paste", "Paste API key or path"),
                Line::from(""),
                Line::from(Span::styled(
                    "Esc, F1, or click outside",
                    Style::default().fg(MUTED).bg(BG_MODAL),
                )),
                Line::from(Span::styled(
                    "to dismiss this dialog.",
                    Style::default().fg(MUTED).bg(BG_MODAL),
                )),
            ];
            frame.render_widget(Paragraph::new(kb_lines).style(Style::default().bg(BG_MODAL)), cols[0]);
            frame.render_widget(Paragraph::new(mouse_lines).style(Style::default().bg(BG_MODAL)), cols[1]);
            None
        }
        Some(Modal::PathPicker {
            kind,
            input,
            candidates,
            selected_candidate,
            candidate_scroll,
        }) => {
            let popup = centered_rect(area, 76, 17);
            frame.render_widget(Clear, popup);
            hitmap.push(popup, ClickTarget::ModalSurface);
            let title = match kind {
                PathPickerKind::WatchFolder => " Add Watched Folder (Tab to complete) ",
                PathPickerKind::MediaAttachment => " Attach Media Query (Tab to complete) ",
            };
            let blk = Block::default()
                .title(Span::styled(
                    title,
                    Style::default().fg(ACCENT_SOFT).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT))
                .style(Style::default().bg(BG_MODAL));
            let inner = blk.inner(popup);
            frame.render_widget(blk, popup);

            let parts = Layout::vertical([
                Constraint::Length(1), // inline path input
                Constraint::Length(1), // hairline
                Constraint::Min(3),    // clickable completion candidates
                Constraint::Length(1), // Confirm / Cancel buttons
            ])
            .split(inner.inner(Margin::new(1, 1)));

            let cur = draw_inline_field(
                frame,
                parts[0],
                input,
                "Type a path (supports ~ and Tab completion)…",
                true,
                hitmap,
                ClickTarget::ModalInput,
            );

            frame.render_widget(
                Paragraph::new("─".repeat(parts[1].width as usize))
                    .style(Style::default().fg(BORDER).bg(BG_MODAL)),
                parts[1],
            );

            hitmap.modal_list_area = parts[2];
            let max_rows = parts[2].height as usize;
            if candidates.is_empty() {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "No matching entries in this directory.",
                        Style::default().fg(MUTED).bg(BG_MODAL),
                    )),
                    parts[2],
                );
            } else {
                let start = (*candidate_scroll).min(candidates.len().saturating_sub(1));
                for (vis_i, (real_i, cand)) in candidates
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(max_rows)
                    .enumerate()
                {
                    let sel = *selected_candidate == Some(real_i);
                    let is_parent = cand == "../";
                    let is_dir = cand.ends_with('/');
                    let bg = if sel { BG_SELECTED } else { BG_MODAL };
                    let r = Rect::new(parts[2].x, parts[2].y + vis_i as u16, parts[2].width, 1);
                    let icon = if is_parent {
                        "◂ "
                    } else if is_dir {
                        "▸ "
                    } else {
                        "· "
                    };
                    let display = if is_parent {
                        ".. (parent directory)".to_string()
                    } else {
                        truncate_middle(cand, parts[2].width.saturating_sub(3) as usize)
                    };
                    let fg = if sel {
                        ACCENT_SOFT
                    } else if is_dir {
                        TEXT
                    } else {
                        TEXT_2
                    };
                    frame.render_widget(
                        Paragraph::new(Line::from(vec![
                            Span::styled(
                                icon,
                                Style::default()
                                    .fg(if is_dir { ACCENT } else { MUTED })
                                    .bg(bg),
                            ),
                            Span::styled(display, Style::default().fg(fg).bg(bg)),
                        ]))
                        .style(Style::default().bg(bg)),
                        r,
                    );
                    hitmap.push(r, ClickTarget::ModalCandidate(real_i));
                }
            }

            let confirm_lbl = match kind {
                PathPickerKind::WatchFolder => " Add Folder ↵ ",
                PathPickerKind::MediaAttachment => " Attach ↵ ",
            };
            let cw = confirm_lbl.chars().count() as u16;
            let cancel_w = 8u16;
            let confirm_rect = Rect::new(parts[3].right().saturating_sub(cw), parts[3].y, cw, 1);
            let cancel_rect = Rect::new(
                confirm_rect.x.saturating_sub(cancel_w + 2),
                parts[3].y,
                cancel_w,
                1,
            );
            render_action(frame, cancel_rect, "Cancel", false, hitmap, ClickTarget::ModalCancel);
            render_action(frame, confirm_rect, confirm_lbl, true, hitmap, ClickTarget::ModalConfirm);

            let hint_w = cancel_rect.x.saturating_sub(parts[3].x + 1);
            frame.render_widget(
                Paragraph::new(Span::styled(
                    truncate_chars(
                        "Tab complete · Click/wheel to browse · Enter confirm",
                        hint_w as usize,
                    ),
                    Style::default().fg(MUTED).bg(BG_MODAL),
                )),
                Rect::new(parts[3].x, parts[3].y, hint_w, 1),
            );

            cur
        }
        None => None,
    }
}

fn draw_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    let right_badge: Option<(String, Color)> = if let Some((msg, is_err)) = state.active_toast() {
        Some((format!(" {msg} "), if is_err { STATUS_WARN } else { ACCENT_SOFT }))
    } else if state.tab == AppTab::Search && !state.hits.is_empty() {
        let tag = if state.is_semantic_current() {
            "semantic"
        } else {
            "offline"
        };
        Some((format!(" {} ({tag}) ", plural(state.hits.len(), "result", "results")), MUTED))
    } else {
        None
    };

    let right_w = right_badge
        .as_ref()
        .map(|(s, _)| (s.chars().count() as u16).min(area.width / 2))
        .unwrap_or(0);
    let cols = Layout::horizontal([Constraint::Min(10), Constraint::Length(right_w)]).split(area);

    let key = |k: &'static str| Span::styled(k, Style::default().fg(TEXT_2));
    let lbl = |l: &'static str| Span::styled(l, Style::default().fg(MUTED));

    let hints = match state.tab {
        AppTab::Search => Line::from(vec![
            Span::raw(" "),
            key("↵"),
            lbl(" search/open  "),
            key("↑↓"),
            lbl(" select  "),
            key("Tab"),
            lbl(" kind  "),
            key("^T"),
            lbl(" mode  "),
            key("^F"),
            lbl(" media  "),
            key("^E"),
            lbl(" preview  "),
            key("F1"),
            lbl(" help"),
        ]),
        AppTab::Folders => Line::from(vec![
            Span::raw(" "),
            key("a"),
            lbl(" add  "),
            key("r"),
            lbl(" rescan  "),
            key("d"),
            lbl(" remove  "),
            key("1–4"),
            lbl(" tabs  "),
            key("q"),
            lbl(" quit"),
        ]),
        AppTab::Daemon => Line::from(vec![
            Span::raw(" "),
            key("s"),
            lbl(" restart  "),
            key("x"),
            lbl(" stop  "),
            key("i"),
            lbl(" service  "),
            key("f"),
            lbl(" follow  "),
            key("wheel"),
            lbl(" logs  "),
            key("q"),
            lbl(" quit"),
        ]),
        AppTab::Settings => Line::from(vec![
            Span::raw(" "),
            key("Tab"),
            lbl(" field  "),
            key("Enter"),
            lbl(" save  "),
            key("^R"),
            lbl(" show/hide  "),
            key("Alt+1–4"),
            lbl(" tabs  "),
            key("^Q"),
            lbl(" quit"),
        ]),
    };
    frame.render_widget(Paragraph::new(hints), cols[0]);

    if let Some((text, col)) = right_badge {
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(&text, cols[1].width as usize),
                Style::default().fg(col),
            ))
            .alignment(Alignment::Right),
            cols[1],
        );
    }
}

fn split_rel(rel: &str) -> (String, String) {
    match rel.rsplit_once('/') {
        Some((dir, name)) => (name.to_string(), dir.to_string()),
        None => (rel.to_string(), String::new()),
    }
}

fn plural(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("{n} {singular}")
    } else {
        format!("{n} {plural}")
    }
}

fn centered_rect(area: Rect, max_w: u16, max_h: u16) -> Rect {
    let w = max_w.min(area.width.saturating_sub(4)).max(20.min(area.width));
    let h = max_h.min(area.height.saturating_sub(2)).max(8.min(area.height));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn wide_bar(ratio: f32, width: usize) -> String {
    let filled = ((ratio.clamp(0.0, 1.0) * width as f32).round() as usize).min(width);
    let mut s = String::with_capacity(width * 3);
    for _ in 0..filled {
        s.push('━');
    }
    for _ in filled..width {
        s.push('─');
    }
    s
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return truncate_chars(s, max_chars);
    }
    let keep = max_chars - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(chars[chars.len() - tail..].iter());
    out
}
