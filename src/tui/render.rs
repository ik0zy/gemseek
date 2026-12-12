//! Obsidian-themed Ratatui renderer for `gemseek tui`.
//! Populates a fresh [`HitMap`] on every frame so mouse click, drag, and wheel hit-testing
//! always match exact rendered layout rectangles across every terminal size (`80×24` to ultrawide).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::desktop::{
    AppTab, format_bytes, format_eta, format_eta_long, format_relative_age, key_source_label,
    kind_filter_label, mode_label, score_label,
};
use crate::tui::input::TextInput;
use crate::tui::preview::supports_visual_preview;
use crate::tui::state::{ClickTarget, HitMap, Modal, PathPickerKind, SettingsField, TuiState};
use crate::types::{FileKind, SearchMode};

const CANVAS: Color = Color::Rgb(0x11, 0x12, 0x14);
const SURFACE: Color = Color::Rgb(0x17, 0x19, 0x1D);
const ELEVATED: Color = Color::Rgb(0x1E, 0x22, 0x2A);
const SELECTED_BG: Color = Color::Rgb(0x23, 0x27, 0x30);
const BORDER: Color = Color::Rgb(0x26, 0x29, 0x30);
const BORDER_STRONG: Color = Color::Rgb(0x3A, 0x40, 0x4D);
const TEXT: Color = Color::Rgb(0xEC, 0xEE, 0xF2);
const TEXT_2: Color = Color::Rgb(0x9E, 0xA5, 0xB2);
const MUTED: Color = Color::Rgb(0x65, 0x6C, 0x78);
const ACCENT: Color = Color::Rgb(0xE2, 0xA8, 0x57);
const ACCENT_DIM: Color = Color::Rgb(0x2B, 0x22, 0x16);
const STATUS_OK: Color = Color::Rgb(0x4E, 0xA8, 0x6A);
const STATUS_WARN: Color = Color::Rgb(0xD9, 0x9B, 0x43);
const STATUS_ERR: Color = Color::Rgb(0xD1, 0x5B, 0x5B);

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
    frame.render_widget(Block::default().style(Style::default().bg(CANVAS)), area);

    let rows = Layout::vertical([
        Constraint::Length(2), // top nav bar + hairline
        Constraint::Min(6),    // active tab body
        Constraint::Length(2), // hairline + status/hint bar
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

fn hairline(width: u16) -> Paragraph<'static> {
    Paragraph::new("─".repeat(width as usize)).style(Style::default().fg(BORDER).bg(CANVAS))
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

fn render_button(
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
            .bg(ACCENT_DIM)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(TEXT_2).bg(ELEVATED)
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(label.to_string(), style)))
            .alignment(Alignment::Center)
            .style(style),
        rect,
    );
    hitmap.push(rect, target);
}

fn draw_top_bar(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    let bar = Rect { height: 1, ..area };
    let rule = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    frame.render_widget(Block::default().style(Style::default().bg(SURFACE)), bar);
    frame.render_widget(hairline(area.width), rule);

    // Brand + clickable tabs on the left
    let mut x = bar.x + 1;
    let show_brand_text = bar.width >= 76;
    let brand_w = if show_brand_text { 10u16 } else { 2u16 };
    if x + brand_w <= bar.right() {
        let spans = if show_brand_text {
            vec![
                Span::styled("◆ ", Style::default().fg(ACCENT).bg(SURFACE)),
                Span::styled(
                    "gemseek",
                    Style::default()
                        .fg(TEXT)
                        .bg(SURFACE)
                        .add_modifier(Modifier::BOLD),
                ),
            ]
        } else {
            vec![Span::styled("◆ ", Style::default().fg(ACCENT).bg(SURFACE))]
        };
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(SURFACE)),
            Rect::new(x, bar.y, brand_w, 1),
        );
        x += brand_w + 1;
    }

    // Reserve right controls: [?] [×]
    let quit_rect = Rect::new(bar.right().saturating_sub(4), bar.y, 3, 1);
    let help_rect = Rect::new(quit_rect.x.saturating_sub(4), bar.y, 3, 1);
    render_button(frame, help_rect, " ? ", false, hitmap, ClickTarget::ToggleHelp);
    render_button(frame, quit_rect, " × ", false, hitmap, ClickTarget::Quit);

    for (idx, tab) in AppTab::ALL.into_iter().enumerate() {
        let active = state.tab == tab;
        let label = format!(" {} {} ", idx + 1, tab.label());
        let w = label.chars().count() as u16;
        if x + w + 2 > help_rect.x {
            break;
        }
        let rect = Rect::new(x, bar.y, w, 1);
        let style = if active {
            Style::default()
                .fg(ACCENT)
                .bg(ACCENT_DIM)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT_2).bg(SURFACE)
        };
        frame.render_widget(Paragraph::new(label).style(style), rect);
        hitmap.push(rect, ClickTarget::Tab(tab));
        x += w + 1;
    }

    // Right status adapts cleanly to available width (zero mid-word truncation)
    let status_right = help_rect.x.saturating_sub(1);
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
        let status_rect = Rect::new(x, bar.y, avail, 1);
        let mut spans = vec![Span::styled("●", Style::default().fg(dot_col).bg(SURFACE))];
        if !text.is_empty() {
            spans.push(Span::styled(
                format!(" {text}"),
                Style::default().fg(MUTED).bg(SURFACE),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans))
                .alignment(Alignment::Right)
                .style(Style::default().bg(SURFACE)),
            status_rect,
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
        Constraint::Length(3), // search prompt bar
        Constraint::Length(2), // filter ribbon + hairline
        Constraint::Min(4),    // results + live preview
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
            .clamp(24, body.width.saturating_sub(32) as u32) as u16;
        let left_rect = Rect::new(body.x, body.y, left_w, body.height);
        let div_rect = Rect::new(body.x + left_w, body.y, 1, body.height);
        let right_x = body.x + left_w + 1;
        let right_rect = Rect::new(
            right_x,
            body.y,
            body.right().saturating_sub(right_x),
            body.height,
        );

        draw_results_list(frame, left_rect, state, hitmap);

        // Draggable vertical divider (3-column forgiving hit target centered on `div_rect`)
        let div_style = if state.dragging_split {
            Style::default().fg(ACCENT).bg(CANVAS)
        } else {
            Style::default().fg(BORDER).bg(CANVAS)
        };
        let div_lines: Vec<Line> = (0..div_rect.height)
            .map(|_| Line::from(Span::styled("│", div_style)))
            .collect();
        frame.render_widget(Paragraph::new(div_lines), div_rect);
        let drag_hit = Rect::new(
            div_rect.x.saturating_sub(1),
            div_rect.y,
            3.min(body.right().saturating_sub(div_rect.x.saturating_sub(1))),
            div_rect.height,
        );
        hitmap.push(drag_hit, ClickTarget::SplitDivider);

        draw_preview_pane(frame, right_rect, state, hitmap);
    } else {
        draw_results_list(frame, body, state, hitmap);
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
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if state.busy { ACCENT } else { BORDER_STRONG }))
        .style(Style::default().bg(SURFACE));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 10 || inner.height == 0 {
        return None;
    }

    let mut right_edge = inner.right();
    let search_label = if state.busy {
        format!(" {spin} Search ")
    } else if state.mode == SearchMode::Keyword && state.media.is_none() {
        " Filter ↵ ".to_string()
    } else {
        " Search ↵ ".to_string()
    };
    let search_w = search_label.chars().count() as u16;
    if right_edge > inner.x + search_w + 6 {
        let btn = Rect::new(right_edge - search_w, inner.y, search_w, 1);
        render_button(frame, btn, &search_label, true, hitmap, ClickTarget::SemanticSearch);
        right_edge = btn.x.saturating_sub(1);
    }

    // On narrow single-pane terminals, offer a 1-click Preview/Results toggle right in the bar
    if narrow && !state.hits.is_empty() {
        let lbl = if state.preview_expanded {
            " Results "
        } else {
            " Preview "
        };
        let pw = lbl.chars().count() as u16;
        if right_edge > inner.x + pw + 8 {
            let r = Rect::new(right_edge - pw, inner.y, pw, 1);
            render_button(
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
        let clr = Rect::new(right_edge - 3, inner.y, 3, 1);
        render_button(frame, clr, " × ", false, hitmap, ClickTarget::ClearSearch);
        right_edge = clr.x.saturating_sub(1);
    }

    if let Some(att) = &state.media {
        let chip = format!(" {} × ", truncate_chars(&att.short_label(), 20));
        let chip_w = chip.chars().count() as u16;
        if right_edge > inner.x + chip_w + 10 {
            let chip_rect = Rect::new(right_edge - chip_w, inner.y, chip_w, 1);
            render_button(frame, chip_rect, &chip, true, hitmap, ClickTarget::ClearMedia);
            right_edge = chip_rect.x.saturating_sub(1);
        }
    }

    let prefix_rect = Rect::new(inner.x, inner.y, 3, 1);
    frame.render_widget(
        Paragraph::new(Span::styled(" ❯ ", Style::default().fg(ACCENT).bg(SURFACE))),
        prefix_rect,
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
            "Search files, code, lyrics, quotes, concepts… (Enter for Gemini)"
        } else {
            "Search files, lyrics, concepts…"
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(ph, input_w as usize),
                Style::default().fg(MUTED).bg(SURFACE),
            )),
            input_rect,
        );
        Some((input_rect.x, input_rect.y))
    } else {
        let (vis, cur_x, _) = state.query.visible_window(input_w as usize);
        frame.render_widget(
            Paragraph::new(Span::styled(vis, Style::default().fg(TEXT).bg(SURFACE))),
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
        return kind_filter_label(kind);
    }
    match kind {
        None => "ALL",
        Some(FileKind::Text) => "TXT",
        Some(FileKind::Code) => "CODE",
        Some(FileKind::Doc) => "DOC",
        Some(FileKind::Pdf) => "PDF",
        Some(FileKind::Image) => "IMG",
        Some(FileKind::Audio) => "AUD",
        Some(FileKind::Video) => "VID",
    }
}

fn draw_filter_ribbon(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    let row = Rect { height: 1, ..area };
    let rule = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    frame.render_widget(Block::default().style(Style::default().bg(CANVAS)), row);
    frame.render_widget(hairline(area.width), rule);

    let compact = row.width < 108;
    let mut right_edge = row.right().saturating_sub(1);

    let media_label = if compact { "+Media" } else { " + Media " };
    let media_w = media_label.chars().count() as u16;
    if right_edge > row.x + media_w + 10 {
        let r = Rect::new(right_edge - media_w, row.y, media_w, 1);
        render_button(frame, r, media_label, state.media.is_some(), hitmap, ClickTarget::AttachMedia);
        right_edge = r.x.saturating_sub(1);
    }

    let score_label_s = if state.broad_scores {
        if compact { "ALL*" } else { " ALL SCORES " }
    } else if compact {
        "SMART"
    } else {
        " SMART "
    };
    let score_w = score_label_s.chars().count() as u16;
    if right_edge > row.x + score_w + 10 {
        let r = Rect::new(right_edge - score_w, row.y, score_w, 1);
        render_button(
            frame,
            r,
            score_label_s,
            state.broad_scores,
            hitmap,
            ClickTarget::BroadScorePill,
        );
        right_edge = r.x.saturating_sub(1);
    }

    let grp_label = if state.chunks_mode {
        if compact { "CHNK" } else { " CHUNKS " }
    } else if compact {
        "FILE"
    } else {
        " FILES "
    };
    let grp_w = grp_label.chars().count() as u16;
    if right_edge > row.x + grp_w + 10 {
        let r = Rect::new(right_edge - grp_w, row.y, grp_w, 1);
        render_button(frame, r, grp_label, state.chunks_mode, hitmap, ClickTarget::ChunksPill);
        right_edge = r.x.saturating_sub(1);
    }

    let mode_s = if compact {
        match state.mode {
            SearchMode::Hybrid => "HYB",
            SearchMode::Vector => "VEC",
            SearchMode::Keyword => "KW",
        }
        .to_string()
    } else {
        format!(" {} ", mode_label(state.mode))
    };
    let mode_w = mode_s.chars().count() as u16;
    if right_edge > row.x + mode_w + 10 {
        let r = Rect::new(right_edge - mode_w, row.y, mode_w, 1);
        render_button(frame, r, &mode_s, true, hitmap, ClickTarget::ModePill);
        right_edge = r.x.saturating_sub(2);
    }

    // Left-aligned modality pills (all 8 fit cleanly even at 80 cols)
    let mut x = row.x + 1;
    let mut kinds: Vec<Option<FileKind>> = vec![None];
    kinds.extend(FileKind::ALL.into_iter().map(Some));

    for k in kinds {
        let raw = compact_kind_label(k, compact);
        let label = if compact {
            raw.to_string()
        } else {
            format!(" {raw} ")
        };
        let w = label.chars().count() as u16;
        if x + w > right_edge {
            break;
        }
        let r = Rect::new(x, row.y, w, 1);
        let active = state.kind == k;
        let style = if active {
            Style::default()
                .fg(ACCENT)
                .bg(ACCENT_DIM)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED).bg(CANVAS)
        };
        frame.render_widget(Paragraph::new(label).style(style), r);
        hitmap.push(r, ClickTarget::KindPill(k));
        x += w + 1;
    }
}

fn draw_results_list(frame: &mut Frame, area: Rect, state: &mut TuiState, hitmap: &mut HitMap) {
    hitmap.results_area = area;
    if area.height == 0 || area.width < 8 {
        return;
    }

    if state.hits.is_empty() {
        let msg = if state.query.is_empty() && state.media.is_none() {
            vec![
                Line::from(Span::styled(
                    "Type to filter offline instantly (0 API calls).",
                    Style::default().fg(TEXT_2),
                )),
                Line::from(Span::styled(
                    "Press Enter or click Search for Gemini multimodal search.",
                    Style::default().fg(MUTED),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Click tabs above, drag the divider, or scroll with mouse wheel.",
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
                Line::from(Span::styled("No offline keyword matches.", Style::default().fg(TEXT_2))),
                Line::from(Span::styled(
                    "Press Enter or click [Search ↵] for Gemini semantic search.",
                    Style::default().fg(MUTED),
                )),
            ]
        };
        frame.render_widget(
            Paragraph::new(msg).wrap(Wrap { trim: false }),
            area.inner(Margin::new(2, 1)),
        );
        return;
    }

    let visible = (area.height as usize / 2).max(1);
    if state.selected < state.results_scroll {
        state.results_scroll = state.selected;
    } else if state.selected >= state.results_scroll + visible {
        state.results_scroll = state.selected + 1 - visible;
    }
    let start = state.results_scroll.min(state.hits.len().saturating_sub(1));

    let max_name_w = area.width.saturating_sub(10) as usize;

    for (vis_idx, (i, hit)) in state
        .hits
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .enumerate()
    {
        let row_y = area.y + (vis_idx as u16) * 2;
        if row_y + 1 >= area.bottom() {
            break;
        }
        let row_rect = Rect::new(area.x, row_y, area.width, 2);
        let selected = i == state.selected;
        let bg = if selected { SELECTED_BG } else { CANVAS };
        let marker = if selected { "▎" } else { " " };
        let name_style = if selected {
            Style::default().fg(TEXT).bg(bg).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT).bg(bg)
        };
        let badge_style = if selected {
            Style::default().fg(ACCENT).bg(bg)
        } else {
            Style::default().fg(MUTED).bg(bg)
        };

        let line1 = Line::from(vec![
            Span::styled(marker, Style::default().fg(ACCENT).bg(bg)),
            Span::styled(format!(" {:<5} ", hit.kind.as_str().to_uppercase()), badge_style),
            Span::styled(truncate_middle(&hit.rel_path, max_name_w), name_style),
        ])
        .style(Style::default().bg(bg));

        let mut meta = format!("{}  ·  {}", hit.locator, score_label(hit));
        if hit.matching_chunks > 1 {
            meta.push_str(&format!("  ·  {} chunks", hit.matching_chunks));
        }
        let spark = hit
            .vector_score
            .map(|v| format!("{}  ", mini_bar(v.clamp(0.0, 1.0), 5)))
            .unwrap_or_default();
        let line2 = Line::from(vec![
            Span::styled("        ", Style::default().bg(bg)),
            Span::styled(spark, Style::default().fg(ACCENT).bg(bg)),
            Span::styled(truncate_chars(&meta, max_name_w), Style::default().fg(MUTED).bg(bg)),
        ])
        .style(Style::default().bg(bg));

        frame.render_widget(Paragraph::new(vec![line1, line2]).style(Style::default().bg(bg)), row_rect);
        hitmap.push(row_rect, ClickTarget::ResultRow(i));
    }
}

fn draw_preview_pane(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    hitmap.preview_area = area;
    if area.width < 12 || area.height < 5 {
        return;
    }
    let inner = area.inner(Margin::new(2, 0));
    if inner.width < 8 || inner.height < 4 {
        return;
    }

    let Some(hit) = state.selected_hit() else {
        let mut lines = vec![
            Line::from(Span::styled(
                "Live Preview",
                Style::default().fg(TEXT_2).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Select any search result to inspect syntax-colored code, highlighted excerpts, or true-color terminal image, PDF page, and video frame previews.",
                Style::default().fg(MUTED),
            )),
        ];
        if let Some(snap) = &state.snapshot {
            let total_files: usize = snap.status.files_by_kind.values().sum();
            let total_chunks: usize = snap.status.chunks_by_kind.values().sum();
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("INDEX   ", Style::default().fg(MUTED)),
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
            lines.push(Line::from(vec![
                Span::styled("DAEMON  ", Style::default().fg(MUTED)),
                Span::styled(
                    format!(
                        "{} · {}/{} RPD · {} pending",
                        if snap.daemon.running {
                            snap.daemon.state.as_str()
                        } else {
                            "stopped"
                        },
                        snap.daemon.daily_calls_count,
                        snap.daemon.rpd_limit,
                        snap.daemon.pending_cached_chunks
                    ),
                    Style::default().fg(TEXT_2),
                ),
            ]));
        }
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            inner.inner(Margin::new(0, 1)),
        );
        return;
    };

    let sections = Layout::vertical([
        Constraint::Length(1), // title + scroll indicator
        Constraint::Length(1), // full path
        Constraint::Length(1), // kind · locator · score · size
        Constraint::Length(1), // action buttons
        Constraint::Length(1), // hairline
        Constraint::Min(2),    // visual + text body
    ])
    .split(inner);

    let scroll_info = if state.text_preview.total_lines > 0 {
        format!(
            " {}/{} ",
            (state.preview_scroll as usize + 1).min(state.text_preview.total_lines),
            state.text_preview.total_lines
        )
    } else {
        String::new()
    };
    let scroll_w = scroll_info.chars().count() as u16;
    let title_cols = Layout::horizontal([Constraint::Min(6), Constraint::Length(scroll_w)]).split(sections[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate_middle(&hit.rel_path, title_cols[0].width as usize),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ))),
        title_cols[0],
    );
    if scroll_w > 0 {
        frame.render_widget(
            Paragraph::new(Span::styled(scroll_info, Style::default().fg(MUTED)))
                .alignment(Alignment::Right),
            title_cols[1],
        );
    }

    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_middle(&hit.path, sections[1].width as usize),
            Style::default().fg(MUTED),
        )),
        sections[1],
    );

    let mut meta_spans = vec![
        Span::styled(
            format!(" {} ", hit.kind.as_str().to_uppercase()),
            Style::default()
                .fg(ACCENT)
                .bg(ACCENT_DIM)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {}  ·  {}", hit.locator, score_label(hit)), Style::default().fg(TEXT_2)),
    ];
    if let Some(sz) = &state.text_preview.file_size {
        meta_spans.push(Span::styled(format!("  ·  {sz}"), Style::default().fg(MUTED)));
    }
    if hit.matching_chunks > 1 {
        meta_spans.push(Span::styled(
            format!("  ·  {} chunks", hit.matching_chunks),
            Style::default().fg(MUTED),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(meta_spans)), sections[2]);

    let mut bx = sections[3].x;
    let btns: [(&str, bool, ClickTarget); 4] = [
        (" Open File ", true, ClickTarget::PreviewOpenFile),
        (" Folder ", false, ClickTarget::PreviewOpenFolder),
        (" Copy Path ", false, ClickTarget::PreviewCopyPath),
        (
            if state.preview_expanded { " Split " } else { " Expand " },
            state.preview_expanded,
            ClickTarget::PreviewToggleExpand,
        ),
    ];
    for (lbl, prim, tgt) in btns {
        let w = lbl.chars().count() as u16;
        if bx + w <= sections[3].right() {
            render_button(frame, Rect::new(bx, sections[3].y, w, 1), lbl, prim, hitmap, tgt);
            bx += w + 1;
        }
    }

    frame.render_widget(hairline(sections[4].width), sections[4]);

    let body = sections[5];
    if supports_visual_preview(hit) && body.height >= 7 {
        let visual_rows = if hit.kind == FileKind::Image {
            (body.height.saturating_sub(3)).max(6)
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

        let vis_area = body_split[0];
        let text_area = body_split[1];

        if let Some(vp) = state.current_visual_preview(hitmap.preview_visual_size) {
            let caption = Line::from(vec![
                Span::styled("PREVIEW  ", Style::default().fg(MUTED)),
                Span::styled(vp.label.clone(), Style::default().fg(TEXT_2)),
            ]);
            let mut lines = Vec::with_capacity(vp.lines.len() + 1);
            lines.push(caption);
            lines.extend(vp.lines.iter().cloned());
            frame.render_widget(Paragraph::new(lines), vis_area);
        } else if state.visual_loading_key.is_some() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "Rendering true-color terminal preview…",
                    Style::default().fg(ACCENT),
                )),
                vis_area,
            );
        } else {
            draw_preview_text_body(frame, body, state);
            return;
        }

        if text_area.height >= 2 {
            draw_preview_text_body(frame, text_area, state);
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
    let compact_h = area.height <= 20;
    let inner = area.inner(Margin::new(2, if compact_h { 0 } else { 1 }));
    if inner.width < 20 || inner.height < 8 {
        return;
    }

    let has_progress = state
        .snapshot
        .as_ref()
        .is_some_and(|s| !s.daemon.watch_roots.is_empty());

    let hdr_h = if compact_h { 1 } else { 2 };
    let prog_h = if has_progress { 2 } else { 0 };
    let rows = Layout::vertical([
        Constraint::Length(hdr_h),  // header + action buttons
        Constraint::Length(prog_h), // overall folder indexing progress + ETA
        Constraint::Min(6),         // watched folders + modalities grid
        Constraint::Length(1),      // DB footer summary
    ])
    .split(inner);

    // Split header horizontally so buttons never overlap title
    let hdr_btns_w = 37u16.min(rows[0].width.saturating_sub(16));
    let hdr = Layout::horizontal([Constraint::Min(14), Constraint::Length(hdr_btns_w)]).split(rows[0]);
    if compact_h {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "Folders & Index",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            )),
            hdr[0],
        );
    } else {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    "Folders & Index",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    truncate_chars(
                        "Managed daemon watch roots, completion ETA, and indexed modalities.",
                        rows[0].width as usize,
                    ),
                    Style::default().fg(MUTED),
                )),
            ]),
            rows[0],
        );
    }

    let mut rx = hdr[1].right();
    for (lbl, prim, tgt) in [
        (" Refresh ", false, ClickTarget::FolderRefresh),
        (" Rescan Now ", false, ClickTarget::FolderRescan),
        (" + Add Folder ", true, ClickTarget::FolderAdd),
    ] {
        let w = lbl.chars().count() as u16;
        if rx >= hdr[1].x + w {
            rx -= w;
            render_button(frame, Rect::new(rx, hdr[1].y, w, 1), lbl, prim, hitmap, tgt);
            rx = rx.saturating_sub(1);
        }
    }

    let Some(snap) = &state.snapshot else {
        frame.render_widget(
            Paragraph::new(Span::styled("Loading index status…", Style::default().fg(MUTED))),
            rows[2],
        );
        return;
    };

    // Overall selected folders progress bar + full-completion ETA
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
        let top_line = Rect::new(rows[1].x, rows[1].y, rows[1].width, 1);
        let top_cols =
            Layout::horizontal([Constraint::Min(12), Constraint::Length(eta_w)]).split(top_line);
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

        let bar_line = Rect::new(rows[1].x, rows[1].y + 1, rows[1].width, 1);
        frame.render_widget(
            Paragraph::new(Span::styled(
                wide_bar(p.percent / 100.0, rows[1].width as usize),
                Style::default().fg(bar_col),
            )),
            bar_line,
        );
    }

    // Side-by-side on wide terminals; smart dynamic height when stacked so all 7 modalities stay visible at 80x24
    let (roots_area, stats_area) = if rows[2].width >= 96 {
        let cols = Layout::horizontal([Constraint::Percentage(54), Constraint::Percentage(46)])
            .spacing(2)
            .split(rows[2]);
        (cols[0], cols[1])
    } else {
        let needed_roots_h = ((snap.daemon.watch_roots.len() as u16) * 2 + 2)
            .clamp(4, rows[2].height.saturating_sub(9).max(4));
        let v = Layout::vertical([Constraint::Length(needed_roots_h), Constraint::Min(9)])
            .split(rows[2]);
        (v[0], v[1])
    };

    // Watched Folders card
    let roots_block = Block::default()
        .title(Span::styled(" WATCHED FOLDERS ", Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let roots_inner = roots_block.inner(roots_area);
    frame.render_widget(roots_block, roots_area);

    if snap.daemon.watch_roots.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No watched folders yet. Press `a` or click [+ Add Folder] to start indexing.",
                Style::default().fg(MUTED).bg(SURFACE),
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
            let bg = if sel { SELECTED_BG } else { SURFACE };
            let row_rect = Rect::new(roots_inner.x, y, roots_inner.width, 2);
            let rm_w = 10u16;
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
                let bar_len = if roots_inner.width >= 56 { 12 } else { 8 };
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
                let sub = format!(
                    "  pdf={}p · audio={}s · video={}s · prune={}",
                    root.pdf_pages, root.audio_secs, root.video_secs, root.prune
                );
                Line::from(Span::styled(
                    truncate_chars(&sub, roots_inner.width.saturating_sub(1) as usize),
                    Style::default().fg(MUTED).bg(bg),
                ))
                .style(Style::default().bg(bg))
            };

            frame.render_widget(Paragraph::new(vec![l1, l2]).style(Style::default().bg(bg)), row_rect);
            hitmap.push(row_rect, ClickTarget::WatchRootRow(idx));

            if roots_inner.width > rm_w + 8 {
                let rm_rect = Rect::new(roots_inner.right() - rm_w - 1, y, rm_w, 1);
                render_button(
                    frame,
                    rm_rect,
                    " Remove ",
                    false,
                    hitmap,
                    ClickTarget::WatchRootRemove(idx),
                );
            }
            y += 2;
        }
    }

    // Indexed Modalities card
    let stats_block = Block::default()
        .title(Span::styled(" INDEXED MODALITIES ", Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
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

    let bar_w = stats_inner.width.saturating_sub(38).clamp(4, 18) as usize;
    let mut lines = Vec::new();
    for kind in FileKind::ALL {
        let f_cnt = snap.status.files_by_kind.get(&kind).copied().unwrap_or(0);
        let c_cnt = snap.status.chunks_by_kind.get(&kind).copied().unwrap_or(0);
        let ratio = if c_cnt == 0 {
            0.0
        } else {
            (c_cnt as f32 / max_chunks as f32).clamp(0.05, 1.0)
        };
        let f_lbl = if f_cnt == 1 { "file " } else { "files" };
        let c_lbl = if c_cnt == 1 { "chunk " } else { "chunks" };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {:<5} ", kind.as_str().to_uppercase()),
                Style::default()
                    .fg(if f_cnt > 0 { ACCENT } else { MUTED })
                    .bg(SURFACE),
            ),
            Span::styled(
                mini_bar(ratio, bar_w),
                Style::default()
                    .fg(if f_cnt > 0 { ACCENT } else { BORDER })
                    .bg(SURFACE),
            ),
            Span::styled(
                format!("  {:>5} {f_lbl} · {:>6} {c_lbl}", f_cnt, c_cnt),
                Style::default()
                    .fg(if f_cnt > 0 { TEXT_2 } else { MUTED })
                    .bg(SURFACE),
            ),
        ]));
    }
    if stats_inner.height >= 9 {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(" TOTAL ", Style::default().fg(TEXT).bg(SURFACE).add_modifier(Modifier::BOLD)),
            Span::styled(
                format!(
                    "{} · {} · {} tokens",
                    plural(total_files, "file", "files"),
                    plural(total_chunks, "chunk", "chunks"),
                    snap.status.total_tokens
                ),
                Style::default().fg(TEXT_2).bg(SURFACE),
            ),
        ]));
    }
    if stats_inner.height >= 13 && !snap.status.roots.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " INDEXED ROOTS",
            Style::default().fg(MUTED).bg(SURFACE),
        )));
        for r in snap.status.roots.iter().take(6) {
            lines.push(Line::from(vec![
                Span::styled(
                    format!(
                        "  {} ",
                        truncate_middle(&r.path, stats_inner.width.saturating_sub(18) as usize)
                    ),
                    Style::default().fg(TEXT_2).bg(SURFACE),
                ),
                Span::styled(
                    format!("({})", plural(r.file_count, "file", "files")),
                    Style::default().fg(MUTED).bg(SURFACE),
                ),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(SURFACE)),
        stats_inner.inner(Margin::new(1, 0)),
    );

    let db_summary = format!(
        "DB: {} ({}) · {} ({}d) · {} pending",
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
    let margin_y = if area.height <= 20 { 0 } else { 1 };
    let inner = area.inner(Margin::new(2, margin_y));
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

    let mut content_lines = 3u16; // RPD line + RPD bar + Session line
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
        Constraint::Length(metrics_h), // quota & progress card
        Constraint::Min(5),            // scrollable logs card
    ])
    .spacing(if area.height <= 20 { 0 } else { 1 })
    .split(inner);

    // Split top row cleanly so buttons NEVER overwrite PID or status
    let svc_lbl = if inner.width < 92 {
        if snap.systemd_installed { " Uninst Svc " } else { " Inst Svc " }
    } else if snap.systemd_installed {
        " Uninstall Service "
    } else {
        " Install Service "
    };
    let start_lbl = if d.running { " Restart " } else { " Start " };
    let btns_total_w =
        (start_lbl.chars().count() + 6 + svc_lbl.chars().count() + 9 + 3) as u16;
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
    let title_text = truncate_chars(
        &format!("Daemon · {run_label}"),
        top_cols[0].width.saturating_sub(3) as usize,
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("● ", Style::default().fg(dot_col)),
            Span::styled(title_text, Style::default().fg(TEXT).add_modifier(Modifier::BOLD)),
        ])),
        top_cols[0],
    );

    let scan_part = d
        .last_scan_at
        .map(|ts| format!(" · last scan {}", format_relative_age(ts)))
        .unwrap_or_default();
    let sub_text = format!(
        "Limits: {} RPM · {} TPM · {} RPD · {}s · conc {}{scan_part}",
        d.rpm_limit, d.tpm_limit, d.rpd_limit, d.interval_secs, d.concurrency
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(&sub_text, hdr_sub.width as usize),
            Style::default().fg(MUTED),
        )),
        hdr_sub,
    );

    let mut rx = top_cols[1].right();
    for (lbl, prim, tgt) in [
        (" Refresh ", false, ClickTarget::DaemonRefresh),
        (svc_lbl, false, ClickTarget::DaemonToggleService),
        (" Stop ", false, ClickTarget::DaemonStop),
        (start_lbl, true, ClickTarget::DaemonStartRestart),
    ] {
        let w = lbl.chars().count() as u16;
        if rx >= top_cols[1].x + w {
            rx -= w;
            render_button(frame, Rect::new(rx, top_cols[1].y, w, 1), lbl, prim, hitmap, tgt);
            rx = rx.saturating_sub(1);
        }
    }

    // Telemetry & progress card
    let card = Block::default()
        .title(Span::styled(" QUOTA & PROGRESS ", Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let m_inner = card.inner(rows[1]);
    frame.render_widget(card, rows[1]);

    let rpd_ratio = if d.rpd_limit > 0 {
        (d.daily_calls_count as f32 / d.rpd_limit as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let max_line_w = m_inner.width.saturating_sub(2) as usize;
    let bar_w = m_inner.width.saturating_sub(2).clamp(10, 84) as usize;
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
            Span::styled(rpd_left.clone(), Style::default().fg(TEXT).bg(SURFACE)),
            Span::styled(
                truncate_chars(&rpd_right, max_line_w.saturating_sub(rpd_left.chars().count())),
                Style::default().fg(MUTED).bg(SURFACE),
            ),
        ]),
        Line::from(Span::styled(
            format!(" {}", wide_bar(rpd_ratio, bar_w)),
            Style::default().fg(rpd_col).bg(SURFACE),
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
                Style::default().fg(TEXT).bg(SURFACE),
            ),
            Span::styled(eta_s, Style::default().fg(col).bg(SURFACE).add_modifier(Modifier::BOLD)),
        ]));
        m_lines.push(Line::from(Span::styled(
            format!(" {}", wide_bar(p.percent / 100.0, bar_w)),
            Style::default().fg(col).bg(SURFACE),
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
            Span::styled(" Current: ", Style::default().fg(MUTED).bg(SURFACE)),
            Span::styled(truncate_middle(file, file_w), Style::default().fg(TEXT_2).bg(SURFACE)),
            Span::styled(chunks_s, Style::default().fg(STATUS_OK).bg(SURFACE)),
        ]));
        m_lines.push(Line::from(Span::styled(
            format!(" {}", wide_bar(ratio, bar_w)),
            Style::default().fg(STATUS_OK).bg(SURFACE),
        )));
    }

    if let Some(resume_at) = active_pause {
        let eta = format_eta(resume_at - now);
        let reason = d.pause_reason.as_deref().unwrap_or("rate limit");
        let pause_msg = format!(" Resumes in {eta} — {reason}");
        m_lines.push(Line::from(Span::styled(
            truncate_chars(&pause_msg, max_line_w),
            Style::default().fg(STATUS_WARN).bg(SURFACE),
        )));
    }

    if let Some(err) = d.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
        let err_msg = format!(" Last error: {err}");
        m_lines.push(Line::from(Span::styled(
            truncate_chars(&err_msg, max_line_w),
            Style::default().fg(STATUS_ERR).bg(SURFACE),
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
        Style::default().fg(MUTED).bg(SURFACE),
    )));

    frame.render_widget(Paragraph::new(m_lines).style(Style::default().bg(SURFACE)), m_inner);

    // Logs card
    let log_title = if rows[2].width >= 76 {
        " DAEMON LOGS (auto-refresh 2.5s · wheel to scroll) "
    } else {
        " DAEMON LOGS "
    };
    let logs_block = Block::default()
        .title(Span::styled(log_title, Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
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
        render_button(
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
            Paragraph::new(Span::styled(
                "No daemon logs yet.",
                Style::default().fg(MUTED).bg(SURFACE),
            )),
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
                Line::from(Span::styled(
                    truncate_chars(l, log_w),
                    Style::default().fg(col).bg(SURFACE),
                ))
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
            Paragraph::new(styled_logs)
                .scroll((scroll_y, 0))
                .style(Style::default().bg(SURFACE)),
            logs_inner.inner(Margin::new(1, 0)),
        );
    }
}

/// Renders a crisp 1-line recessed Obsidian input field (`▎ value`) that never overflows or
/// collides even inside compact `80×24` terminal windows.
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
    let bg = if focused { SELECTED_BG } else { ELEVATED };
    let bar_fg = if focused { ACCENT } else { BORDER_STRONG };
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
    let inner = area.inner(Margin::new(2, if compact_h { 0 } else { 1 }));
    if inner.width < 32 || inner.height < 16 {
        return None;
    }

    let rows = Layout::vertical([
        Constraint::Length(1), // title + inline hint
        Constraint::Length(5), // API Key card (3 inner lines)
        Constraint::Length(6), // Pacing card (4 inner lines)
        Constraint::Min(4),    // Environment card (2+ inner lines)
    ])
    .spacing(if compact_h { 0 } else { 1 })
    .split(inner);

    // Title row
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

    // 1. API Key Card (exact 5 rows: border + active + input row + perm path + border)
    let key_card = Block::default()
        .title(Span::styled(" GEMINI API KEY ", Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let ki = key_card.inner(rows[1]).inner(Margin::new(1, 0));
    frame.render_widget(key_card, rows[1]);

    if ki.height >= 3 {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Active key: ", Style::default().fg(MUTED).bg(SURFACE)),
                Span::styled(
                    truncate_chars(&key_status, ki.width.saturating_sub(12) as usize),
                    Style::default().fg(TEXT).bg(SURFACE),
                ),
            ])),
            Rect::new(ki.x, ki.y, ki.width, 1),
        );

        let btn_clear_w = 7u16;
        let btn_save_w = 10u16;
        let btn_eye_w = 6u16;
        let inp_w = ki
            .width
            .saturating_sub(btn_clear_w + btn_save_w + btn_eye_w + 3)
            .max(12);
        let inp_rect = Rect::new(ki.x, ki.y + 1, inp_w, 1);
        if let Some(pos) = draw_inline_field(
            frame,
            inp_rect,
            &state.api_key_input,
            "Paste Gemini API key…",
            state.settings_field == SettingsField::ApiKey,
            hitmap,
            ClickTarget::SettingsField(SettingsField::ApiKey),
        ) {
            cursor_pos = Some(pos);
        }

        let mut bx = inp_rect.right() + 1;
        let eye_lbl = if state.api_key_input.is_masked_hidden() {
            " Show "
        } else {
            " Hide "
        };
        if bx + btn_eye_w <= ki.right() {
            render_button(
                frame,
                Rect::new(bx, ki.y + 1, btn_eye_w, 1),
                eye_lbl,
                false,
                hitmap,
                ClickTarget::SettingsToggleReveal,
            );
            bx += btn_eye_w + 1;
        }
        if bx + btn_save_w <= ki.right() {
            render_button(
                frame,
                Rect::new(bx, ki.y + 1, btn_save_w, 1),
                " Save Key ",
                true,
                hitmap,
                ClickTarget::SettingsSaveKey,
            );
            bx += btn_save_w + 1;
        }
        if bx + btn_clear_w <= ki.right() {
            render_button(
                frame,
                Rect::new(bx, ki.y + 1, btn_clear_w, 1),
                " Clear ",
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
                Style::default().fg(MUTED).bg(SURFACE),
            )),
            Rect::new(ki.x, ki.y + 2, ki.width, 1),
        );
    }

    // 2. Pacing & Rate Limiting Card (exact 6 rows: border + 2 label/field pairs + border)
    let pace_card = Block::default()
        .title(Span::styled(
            " DAEMON PACING (0 = UNLIMITED) ",
            Style::default().fg(MUTED),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let pi = pace_card.inner(rows[2]).inner(Margin::new(1, 0));
    frame.render_widget(pace_card, rows[2]);

    let unlim_w = 11u16;
    let free_w = 11u16;
    if rows[2].width > unlim_w + free_w + 34 {
        let u_rect = Rect::new(rows[2].right() - unlim_w - 2, rows[2].y, unlim_w, 1);
        let f_rect = Rect::new(u_rect.x - free_w - 1, rows[2].y, free_w, 1);
        render_button(frame, f_rect, " Free Tier ", false, hitmap, ClickTarget::SettingsPresetFree);
        render_button(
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
                Paragraph::new(Span::styled(lbl, Style::default().fg(TEXT_2).bg(SURFACE))),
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
                Paragraph::new(Span::styled(lbl, Style::default().fg(TEXT_2).bg(SURFACE))),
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
        render_button(
            frame,
            save_rect,
            " Save & Apply ",
            true,
            hitmap,
            ClickTarget::SettingsSavePacing,
        );
    }

    // 3. Environment & External Tools Card
    let env_card = Block::default()
        .title(Span::styled(" ENVIRONMENT & TOOLS ", Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let ei = env_card.inner(rows[3]).inner(Margin::new(1, 0));
    frame.render_widget(env_card, rows[3]);

    let mut tool_spans = vec![Span::styled("Tools: ", Style::default().fg(MUTED).bg(SURFACE))];
    for known in ["ffmpeg", "ffprobe", "soffice", "magick", "heif-convert"] {
        let present = tools.iter().any(|t| t == known);
        tool_spans.push(Span::styled(
            if present { "● " } else { "○ " },
            Style::default()
                .fg(if present { STATUS_OK } else { MUTED })
                .bg(SURFACE),
        ));
        tool_spans.push(Span::styled(
            format!("{known}  "),
            Style::default()
                .fg(if present { TEXT_2 } else { MUTED })
                .bg(SURFACE),
        ));
    }

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(tool_spans),
            Line::from(vec![
                Span::styled("Index DB: ", Style::default().fg(MUTED).bg(SURFACE)),
                Span::styled(
                    truncate_middle(&ctx.db_path.display().to_string(), ei.width.saturating_sub(11) as usize),
                    Style::default().fg(TEXT_2).bg(SURFACE),
                ),
            ]),
        ])
        .style(Style::default().bg(SURFACE)),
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
                    " KEYBOARD & MOUSE CONTROLS ",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .style(Style::default().bg(SURFACE));
            let inner = blk.inner(popup);
            frame.render_widget(blk, popup);

            let close_rect = Rect::new(popup.right().saturating_sub(9), popup.y, 7, 1);
            render_button(frame, close_rect, " Close ", true, hitmap, ClickTarget::ModalCancel);

            let cols = Layout::horizontal([Constraint::Percentage(52), Constraint::Percentage(48)])
                .spacing(1)
                .split(inner.inner(Margin::new(1, 0)));

            let row = |k: &'static str, d: &'static str| {
                Line::from(vec![
                    Span::styled(format!("{k:<12} "), Style::default().fg(ACCENT).bg(SURFACE)),
                    Span::styled(d, Style::default().fg(TEXT_2).bg(SURFACE)),
                ])
            };
            let kb_lines = vec![
                Line::from(Span::styled(
                    "KEYBOARD",
                    Style::default()
                        .fg(TEXT)
                        .bg(SURFACE)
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
                        .bg(SURFACE)
                        .add_modifier(Modifier::BOLD),
                )),
                row("Click tab", "Switch workspace views"),
                row("Click pills", "Filter kind/mode/score"),
                row("Click row", "Select & preview"),
                row("Double-clk", "Open file (xdg-open)"),
                row("Wheel", "Scroll under cursor"),
                row("Drag │", "Resize split divider"),
                row("Click field", "Focus & place cursor"),
                row("Paste", "Paste API key or path"),
                Line::from(""),
                Line::from(Span::styled(
                    "Esc, F1, or click outside",
                    Style::default().fg(MUTED).bg(SURFACE),
                )),
                Line::from(Span::styled(
                    "to dismiss this dialog.",
                    Style::default().fg(MUTED).bg(SURFACE),
                )),
            ];
            frame.render_widget(Paragraph::new(kb_lines).style(Style::default().bg(SURFACE)), cols[0]);
            frame.render_widget(Paragraph::new(mouse_lines).style(Style::default().bg(SURFACE)), cols[1]);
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
                PathPickerKind::WatchFolder => " ADD WATCHED FOLDER (Tab to complete) ",
                PathPickerKind::MediaAttachment => " ATTACH IMAGE / AUDIO / VIDEO (Tab to complete) ",
            };
            let blk = Block::default()
                .title(Span::styled(
                    title,
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .style(Style::default().bg(SURFACE));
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
                    .style(Style::default().fg(BORDER).bg(SURFACE)),
                parts[1],
            );

            hitmap.modal_list_area = parts[2];
            let max_rows = parts[2].height as usize;
            if candidates.is_empty() {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "No matching entries in this directory.",
                        Style::default().fg(MUTED).bg(SURFACE),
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
                    let bg = if sel { SELECTED_BG } else { SURFACE };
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
                        ACCENT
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
            let cancel_w = 10u16;
            let confirm_rect = Rect::new(parts[3].right().saturating_sub(cw), parts[3].y, cw, 1);
            let cancel_rect = Rect::new(
                confirm_rect.x.saturating_sub(cancel_w + 1),
                parts[3].y,
                cancel_w,
                1,
            );
            render_button(frame, cancel_rect, " Cancel ", false, hitmap, ClickTarget::ModalCancel);
            render_button(frame, confirm_rect, confirm_lbl, true, hitmap, ClickTarget::ModalConfirm);

            let hint_w = cancel_rect.x.saturating_sub(parts[3].x + 1);
            frame.render_widget(
                Paragraph::new(Span::styled(
                    truncate_chars(
                        "Tab complete · Click/wheel to browse · Enter confirm",
                        hint_w as usize,
                    ),
                    Style::default().fg(MUTED).bg(SURFACE),
                )),
                Rect::new(parts[3].x, parts[3].y, hint_w, 1),
            );

            cur
        }
        None => None,
    }
}

fn draw_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    let rule = Rect { height: 1, ..area };
    let bar = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    frame.render_widget(hairline(area.width), rule);
    frame.render_widget(Block::default().style(Style::default().bg(SURFACE)), bar);

    let right_badge: Option<(String, Color)> = if let Some((msg, is_err)) = state.active_toast() {
        Some((format!(" {msg} "), if is_err { STATUS_WARN } else { ACCENT }))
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
        .map(|(s, _)| (s.chars().count() as u16).min(bar.width / 2))
        .unwrap_or(0);
    let cols = Layout::horizontal([Constraint::Min(10), Constraint::Length(right_w)]).split(bar);

    let key = |k: &'static str| Span::styled(k, Style::default().fg(TEXT).bg(SURFACE));
    let lbl = |l: &'static str| Span::styled(l, Style::default().fg(MUTED).bg(SURFACE));

    let hints = match state.tab {
        AppTab::Search => Line::from(vec![
            Span::styled(" ", Style::default().bg(SURFACE)),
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
            Span::styled(" ", Style::default().bg(SURFACE)),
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
            Span::styled(" ", Style::default().bg(SURFACE)),
            key("s"),
            lbl(" start/restart  "),
            key("x"),
            lbl(" stop  "),
            key("i"),
            lbl(" service  "),
            key("f"),
            lbl(" follow  "),
            key("↑↓/wheel"),
            lbl(" logs  "),
            key("q"),
            lbl(" quit"),
        ]),
        AppTab::Settings => Line::from(vec![
            Span::styled(" ", Style::default().bg(SURFACE)),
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
    frame.render_widget(Paragraph::new(hints).style(Style::default().bg(SURFACE)), cols[0]);

    if let Some((text, col)) = right_badge {
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(&text, cols[1].width as usize),
                Style::default().fg(col).bg(SURFACE),
            ))
            .alignment(Alignment::Right),
            cols[1],
        );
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

fn mini_bar(ratio: f32, width: usize) -> String {
    let filled = ((ratio.clamp(0.0, 1.0) * width as f32).round() as usize).min(width);
    let mut s = String::with_capacity(width * 3);
    for _ in 0..filled {
        s.push('█');
    }
    for _ in filled..width {
        s.push('░');
    }
    s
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
