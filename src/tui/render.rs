//! Obsidian-themed Ratatui renderer for `gemseek tui`.
//! Populates a fresh [`HitMap`] on every frame so mouse click, drag, and wheel hit-testing
//! always match exact rendered layout rectangles across resizes and split-pane drags.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::desktop::{
    AppTab, format_bytes, format_eta, key_source_label, kind_filter_label, mode_label, score_label,
};
use crate::tui::input::TextInput;
use crate::tui::preview::supports_visual_preview;
use crate::tui::state::{ClickTarget, HitMap, Modal, PathPickerKind, SettingsField, TuiState};
use crate::types::FileKind;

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
        // Clicking outside modal closes it.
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
    } else if state == "error" {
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
    let brand_w = 11u16;
    if x + brand_w <= bar.right() {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("◆ ", Style::default().fg(ACCENT).bg(SURFACE)),
                Span::styled(
                    "gemseek",
                    Style::default()
                        .fg(TEXT)
                        .bg(SURFACE)
                        .add_modifier(Modifier::BOLD),
                ),
            ])),
            Rect::new(x, bar.y, brand_w, 1),
        );
        x += brand_w + 1;
    }

    for (idx, tab) in AppTab::ALL.into_iter().enumerate() {
        let active = state.tab == tab;
        let label = format!(" {} {} ", idx + 1, tab.label());
        let w = label.chars().count() as u16;
        if x + w + 1 > bar.right().saturating_sub(14) {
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

    // Right: daemon status dot + [?] help + [×] quit
    let quit_rect = Rect::new(bar.right().saturating_sub(4), bar.y, 3, 1);
    let help_rect = Rect::new(quit_rect.x.saturating_sub(4), bar.y, 3, 1);
    render_button(frame, help_rect, " ? ", false, hitmap, ClickTarget::ToggleHelp);
    render_button(frame, quit_rect, " × ", false, hitmap, ClickTarget::Quit);

    let status_right = help_rect.x.saturating_sub(2);
    if status_right > x + 6 {
        let (dot_col, summary) = match &state.snapshot {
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
                )
            }
            None => (MUTED, "offline".to_string()),
        };
        let avail = status_right.saturating_sub(x);
        let status_rect = Rect::new(x, bar.y, avail, 1);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("● ", Style::default().fg(dot_col).bg(SURFACE)),
                Span::styled(summary, Style::default().fg(MUTED).bg(SURFACE)),
            ]))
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

    let cursor_pos = draw_search_bar(frame, sections[0], state, hitmap, spin);
    draw_filter_ribbon(frame, sections[1], state, hitmap);

    let body = sections[2];
    hitmap.split_area = body;

    if state.preview_expanded {
        draw_preview_pane(frame, body, state, hitmap);
    } else if body.width >= 88 {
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

    // Reserve right side for buttons: [Search ↵] and optional [×] and media chip
    let mut right_edge = inner.right();
    let search_label = if state.busy {
        format!(" {spin} Search ")
    } else {
        " Search ↵ ".to_string()
    };
    let search_w = search_label.chars().count() as u16;
    if right_edge > inner.x + search_w + 6 {
        let btn = Rect::new(right_edge - search_w, inner.y, search_w, 1);
        render_button(frame, btn, &search_label, true, hitmap, ClickTarget::SemanticSearch);
        right_edge = btn.x.saturating_sub(1);
    }

    if !state.query.is_empty() && right_edge > inner.x + 8 {
        let clr = Rect::new(right_edge - 3, inner.y, 3, 1);
        render_button(frame, clr, " × ", false, hitmap, ClickTarget::ClearSearch);
        right_edge = clr.x.saturating_sub(1);
    }

    if let Some(att) = &state.media {
        let chip = format!(" {} × ", truncate_chars(&att.short_label(), 22));
        let chip_w = chip.chars().count() as u16;
        if right_edge > inner.x + chip_w + 10 {
            let chip_rect = Rect::new(right_edge - chip_w, inner.y, chip_w, 1);
            render_button(frame, chip_rect, &chip, true, hitmap, ClickTarget::ClearMedia);
            right_edge = chip_rect.x.saturating_sub(1);
        }
    }

    // Prefix `❯ `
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
        frame.render_widget(
            Paragraph::new(Span::styled(
                "Search files, code, lyrics, quotes, concepts… (Enter for Gemini)",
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

fn draw_filter_ribbon(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    let row = Rect { height: 1, ..area };
    let rule = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    frame.render_widget(Block::default().style(Style::default().bg(CANVAS)), row);
    frame.render_widget(hairline(area.width), rule);

    // Right-aligned toggles first so we know how much space remains for kind pills.
    let mut right_edge = row.right().saturating_sub(1);

    let media_label = " + Media ";
    let media_w = media_label.chars().count() as u16;
    if right_edge > row.x + media_w + 10 {
        let r = Rect::new(right_edge - media_w, row.y, media_w, 1);
        render_button(frame, r, media_label, state.media.is_some(), hitmap, ClickTarget::AttachMedia);
        right_edge = r.x.saturating_sub(1);
    }

    let score_label_s = if state.broad_scores {
        " ALL SCORES "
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
        " CHUNKS "
    } else {
        " FILES "
    };
    let grp_w = grp_label.chars().count() as u16;
    if right_edge > row.x + grp_w + 10 {
        let r = Rect::new(right_edge - grp_w, row.y, grp_w, 1);
        render_button(frame, r, grp_label, state.chunks_mode, hitmap, ClickTarget::ChunksPill);
        right_edge = r.x.saturating_sub(1);
    }

    let mode_s = format!(" {} ", mode_label(state.mode));
    let mode_w = mode_s.chars().count() as u16;
    if right_edge > row.x + mode_w + 10 {
        let r = Rect::new(right_edge - mode_w, row.y, mode_w, 1);
        render_button(frame, r, &mode_s, true, hitmap, ClickTarget::ModePill);
        right_edge = r.x.saturating_sub(2);
    }

    // Left-aligned modality pills
    let mut x = row.x + 1;
    let mut kinds: Vec<Option<FileKind>> = vec![None];
    kinds.extend(FileKind::ALL.into_iter().map(Some));

    for k in kinds {
        let label = format!(" {} ", kind_filter_label(k));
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
                    "Tip: click tabs above, drag the vertical divider, or scroll with mouse wheel.",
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
                    "Press Enter or click [Search ↵] to run Gemini semantic search.",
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
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled("Live Preview", Style::default().fg(TEXT_2).add_modifier(Modifier::BOLD))),
                Line::from(""),
                Line::from(Span::styled(
                    "Select any search hit to inspect syntax-colored code, highlighted excerpts, or true-color terminal image/video/PDF previews.",
                    Style::default().fg(MUTED),
                )),
            ])
            .wrap(Wrap { trim: false }),
            inner.inner(Margin::new(0, 1)),
        );
        return;
    };

    // Header: title, path, metadata, action bar, hairline (5 rows)
    let sections = Layout::vertical([
        Constraint::Length(1), // title + scroll indicator
        Constraint::Length(1), // full path
        Constraint::Length(1), // kind · locator · score · size
        Constraint::Length(1), // action buttons
        Constraint::Length(1), // hairline
        Constraint::Min(2),    // visual + text body
    ])
    .split(inner);

    // Row 0: title + scroll status
    let scroll_info = if state.text_preview.total_lines > 0 {
        format!(
            " {}/{} ",
            (state.preview_scroll as usize + 1).min(state.text_preview.total_lines),
            state.text_preview.total_lines
        )
    } else {
        String::new()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate_middle(
                &hit.rel_path,
                sections[0].width.saturating_sub(scroll_info.len() as u16 + 1) as usize,
            ),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ))),
        sections[0],
    );
    if !scroll_info.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(scroll_info, Style::default().fg(MUTED)))
                .alignment(Alignment::Right),
            sections[0],
        );
    }

    // Row 1: full path
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_middle(&hit.path, sections[1].width as usize),
            Style::default().fg(MUTED),
        )),
        sections[1],
    );

    // Row 2: metadata ribbon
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

    // Row 3: clickable action buttons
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

    // Row 4: hairline
    frame.render_widget(hairline(sections[4].width), sections[4]);

    // Body: optional true-color half-block visual preview + scrollable highlighted text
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
            // Visual decoder returned None (e.g. missing tool or unsupported format): give text full space.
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
    let inner = area.inner(Margin::new(2, 1));
    if inner.width < 20 || inner.height < 6 {
        return;
    }

    let rows = Layout::vertical([
        Constraint::Length(2), // header + action buttons
        Constraint::Min(5),    // main grid
        Constraint::Length(2), // DB footer summary
    ])
    .split(inner);

    // Header row
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                "Folders & Index",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Managed daemon watch roots and indexed files by modality.",
                Style::default().fg(MUTED),
            )),
        ]),
        rows[0],
    );

    // Header buttons on the right
    let mut rx = rows[0].right();
    let header_btns = [
        (" Refresh ", false, ClickTarget::FolderRefresh),
        (" Rescan Now ", false, ClickTarget::FolderRescan),
        (" + Add Folder ", true, ClickTarget::FolderAdd),
    ];
    for (lbl, prim, tgt) in header_btns {
        let w = lbl.chars().count() as u16;
        if rx > rows[0].x + w + 24 {
            rx -= w;
            render_button(frame, Rect::new(rx, rows[0].y, w, 1), lbl, prim, hitmap, tgt);
            rx = rx.saturating_sub(1);
        }
    }

    let Some(snap) = &state.snapshot else {
        frame.render_widget(
            Paragraph::new(Span::styled("Loading index status…", Style::default().fg(MUTED))),
            rows[1],
        );
        return;
    };

    // Body: split horizontally on wide terminals (>= 96 cols)
    let (roots_area, stats_area) = if rows[1].width >= 96 {
        let cols = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
            .spacing(2)
            .split(rows[1]);
        (cols[0], cols[1])
    } else {
        let v = Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)])
            .spacing(1)
            .split(rows[1]);
        (v[0], v[1])
    };

    // Left: Watched Folders card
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
                "No watched folders yet. Press `a` or click [+ Add Folder] to start background indexing.",
                Style::default().fg(MUTED).bg(SURFACE),
            ))
            .wrap(Wrap { trim: false }),
            roots_inner.inner(Margin::new(1, 1)),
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
            let text_w = roots_inner.width.saturating_sub(rm_w + 2);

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
            let l2 = Line::from(Span::styled(
                format!(
                    "  pdf={}p · audio={}s · video={}s · prune={}",
                    root.pdf_pages, root.audio_secs, root.video_secs, root.prune
                ),
                Style::default().fg(MUTED).bg(bg),
            ))
            .style(Style::default().bg(bg));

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
            y += 3;
        }
    }

    // Right: Modality breakdown + Indexed Roots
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

    let bar_w = stats_inner.width.saturating_sub(34).clamp(6, 20) as usize;
    let mut lines = Vec::new();
    for kind in FileKind::ALL {
        let f_cnt = snap.status.files_by_kind.get(&kind).copied().unwrap_or(0);
        let c_cnt = snap.status.chunks_by_kind.get(&kind).copied().unwrap_or(0);
        let ratio = if c_cnt == 0 {
            0.0
        } else {
            (c_cnt as f32 / max_chunks as f32).clamp(0.05, 1.0)
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {:<6} ", kind.as_str().to_uppercase()),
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
                format!("  {:>5} files · {:>6} chunks", f_cnt, c_cnt),
                Style::default()
                    .fg(if f_cnt > 0 { TEXT_2 } else { MUTED })
                    .bg(SURFACE),
            ),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(" TOTAL  ", Style::default().fg(TEXT).bg(SURFACE).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("{total_files} files · {total_chunks} chunks · {} tokens", snap.status.total_tokens),
            Style::default().fg(TEXT_2).bg(SURFACE),
        ),
    ]));
    if !snap.status.roots.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " INDEXED ROOTS",
            Style::default().fg(MUTED).bg(SURFACE),
        )));
        for r in snap.status.roots.iter().take(6) {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {} ", truncate_middle(&r.path, stats_inner.width.saturating_sub(16) as usize)),
                    Style::default().fg(TEXT_2).bg(SURFACE),
                ),
                Span::styled(format!("({} files)", r.file_count), Style::default().fg(MUTED).bg(SURFACE)),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(SURFACE)),
        stats_inner.inner(Margin::new(1, 0)),
    );

    // Bottom DB summary strip
    let db_summary = format!(
        "DB: {} ({})  ·  Model: {} ({}d)  ·  Pending cache: {} chunks",
        snap.status.db_path,
        format_bytes(snap.status.db_size_bytes),
        snap.status.model,
        snap.status.dimensions,
        snap.status.pending_cached_chunks
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(&db_summary, rows[2].width as usize),
            Style::default().fg(MUTED),
        )),
        rows[2].inner(Margin::new(0, 1)),
    );
}

fn draw_daemon_tab(frame: &mut Frame, area: Rect, state: &TuiState, hitmap: &mut HitMap) {
    let inner = area.inner(Margin::new(2, 1));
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

    let metrics_h = if d.current_file.is_some() { 8 } else { 6 }
        + if d.resume_at.is_some() { 1 } else { 0 };

    let rows = Layout::vertical([
        Constraint::Length(2),         // header + buttons
        Constraint::Length(metrics_h), // quota & progress card
        Constraint::Min(5),            // scrollable logs card
    ])
    .spacing(1)
    .split(inner);

    // Header
    let dot_col = daemon_dot_color(d.running, &d.state);
    let run_label = if d.running {
        format!("{} (pid {})", d.state, d.pid.unwrap_or(0))
    } else {
        d.state.clone()
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("● ", Style::default().fg(dot_col)),
                Span::styled(
                    format!("Daemon · {run_label}"),
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
                format!(
                    "Limits: {} RPM · {} TPM · {} RPD · interval {}s · conc {}",
                    d.rpm_limit, d.tpm_limit, d.rpd_limit, d.interval_secs, d.concurrency
                ),
                Style::default().fg(MUTED),
            )),
        ]),
        rows[0],
    );

    // Control buttons on the right
    let mut rx = rows[0].right();
    let svc_lbl = if snap.systemd_installed {
        " Uninstall Service "
    } else {
        " Install Service "
    };
    let start_lbl = if d.running { " Restart " } else { " Start " };
    let ctrls = [
        (" Refresh ", false, ClickTarget::DaemonRefresh),
        (svc_lbl, false, ClickTarget::DaemonToggleService),
        (" Stop ", false, ClickTarget::DaemonStop),
        (start_lbl, true, ClickTarget::DaemonStartRestart),
    ];
    for (lbl, prim, tgt) in ctrls {
        let w = lbl.chars().count() as u16;
        if rx > rows[0].x + w + 22 {
            rx -= w;
            render_button(frame, Rect::new(rx, rows[0].y, w, 1), lbl, prim, hitmap, tgt);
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
    let bar_w = m_inner.width.saturating_sub(4).clamp(12, 80) as usize;
    let rpd_col = if rpd_ratio >= 0.92 { STATUS_WARN } else { ACCENT };
    let mut m_lines = vec![
        Line::from(vec![
            Span::styled(
                format!(
                    " Daily API Calls ({} PT): {} / {} ({:.0}%)",
                    d.daily_calls_date,
                    d.daily_calls_count,
                    d.rpd_limit,
                    rpd_ratio * 100.0
                ),
                Style::default().fg(TEXT).bg(SURFACE),
            ),
            Span::styled(
                format!(
                    "   ·   Total tokens: {}   ·   Pending cache: {}",
                    snap.status.total_tokens, d.pending_cached_chunks
                ),
                Style::default().fg(MUTED).bg(SURFACE),
            ),
        ]),
        Line::from(Span::styled(
            format!(" {}", wide_bar(rpd_ratio, bar_w)),
            Style::default().fg(rpd_col).bg(SURFACE),
        )),
    ];

    if let Some(file) = &d.current_file {
        let cur = d.current_chunk.unwrap_or(0);
        let tot = d.current_file_chunks.unwrap_or(0);
        let ratio = if tot > 0 {
            (cur as f32 / tot as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        m_lines.push(Line::from(vec![
            Span::styled(" Current: ", Style::default().fg(MUTED).bg(SURFACE)),
            Span::styled(
                truncate_middle(file, m_inner.width.saturating_sub(28) as usize),
                Style::default().fg(TEXT_2).bg(SURFACE),
            ),
            Span::styled(format!("  ({cur}/{tot} chunks)"), Style::default().fg(STATUS_OK).bg(SURFACE)),
        ]));
        m_lines.push(Line::from(Span::styled(
            format!(" {}", wide_bar(ratio, bar_w)),
            Style::default().fg(STATUS_OK).bg(SURFACE),
        )));
    }

    if let Some(resume_at) = d.resume_at {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|t| t.as_secs() as i64)
            .unwrap_or(0);
        if resume_at > now {
            m_lines.push(Line::from(Span::styled(
                format!(
                    " Paused ({}) — resumes in {}",
                    d.pause_reason.as_deref().unwrap_or("rate limit"),
                    format_eta(resume_at - now)
                ),
                Style::default().fg(STATUS_WARN).bg(SURFACE),
            )));
        }
    }

    m_lines.push(Line::from(Span::styled(
        format!(
            " Session: {} files · {} embedded · {} reused · {} API calls · {} tokens",
            d.session_files_indexed,
            d.session_chunks_embedded,
            d.session_chunks_reused,
            d.session_api_calls,
            d.session_tokens
        ),
        Style::default().fg(MUTED).bg(SURFACE),
    )));

    frame.render_widget(Paragraph::new(m_lines).style(Style::default().bg(SURFACE)), m_inner);

    // Logs card
    let logs_block = Block::default()
        .title(Span::styled(
            " DAEMON LOGS (auto-refresh 2.5s · scroll with mouse wheel) ",
            Style::default().fg(MUTED),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let logs_inner = logs_block.inner(rows[2]);
    frame.render_widget(logs_block, rows[2]);
    hitmap.logs_area = logs_inner;

    // Follow button in top-right border of logs card
    let follow_lbl = if state.logs_follow {
        " Follow: ON "
    } else {
        " Follow: OFF "
    };
    let fw = follow_lbl.chars().count() as u16;
    if rows[2].width > fw + 20 {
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
                Line::from(Span::styled(l.clone(), Style::default().fg(col).bg(SURFACE)))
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

fn draw_settings_tab(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    hitmap: &mut HitMap,
    ctx: &RenderCtx<'_>,
) -> Option<(u16, u16)> {
    let inner = area.inner(Margin::new(2, 1));
    if inner.width < 30 || inner.height < 14 {
        return None;
    }

    let rows = Layout::vertical([
        Constraint::Length(2), // title
        Constraint::Length(7), // API Key card
        Constraint::Length(9), // Pacing card
        Constraint::Min(4),    // Environment card
    ])
    .spacing(1)
    .split(inner);

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                "Settings & Credentials",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Click any field or press Tab to move, paste keys directly, Enter to save.",
                Style::default().fg(MUTED),
            )),
        ]),
        rows[0],
    );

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

    // 1. API Key Card
    let key_card = Block::default()
        .title(Span::styled(" GEMINI API KEY ", Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let ki = key_card.inner(rows[1]);
    frame.render_widget(key_card, rows[1]);

    let key_rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .split(ki.inner(Margin::new(1, 0)));

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("Active key: ", Style::default().fg(MUTED).bg(SURFACE)),
            Span::styled(key_status, Style::default().fg(TEXT).bg(SURFACE)),
        ])),
        key_rows[0],
    );

    // Input + [Show/Hide] + [Save Key] + [Clear]
    let btn_clear_w = 9u16;
    let btn_save_w = 12u16;
    let btn_eye_w = 8u16;
    let inp_w = key_rows[1]
        .width
        .saturating_sub(btn_clear_w + btn_save_w + btn_eye_w + 3)
        .max(12);
    let inp_rect = Rect::new(key_rows[1].x, key_rows[1].y, inp_w, 3);
    if let Some(pos) = draw_input_box(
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

    let btn_y = key_rows[1].y + 1;
    let mut bx = inp_rect.right() + 1;
    let eye_lbl = if state.api_key_input.is_masked_hidden() {
        " Show "
    } else {
        " Hide "
    };
    if bx + btn_eye_w <= key_rows[1].right() {
        render_button(
            frame,
            Rect::new(bx, btn_y, btn_eye_w, 1),
            eye_lbl,
            false,
            hitmap,
            ClickTarget::SettingsToggleReveal,
        );
        bx += btn_eye_w + 1;
    }
    if bx + btn_save_w <= key_rows[1].right() {
        render_button(
            frame,
            Rect::new(bx, btn_y, btn_save_w, 1),
            " Save Key ",
            true,
            hitmap,
            ClickTarget::SettingsSaveKey,
        );
        bx += btn_save_w + 1;
    }
    if bx + btn_clear_w <= key_rows[1].right() {
        render_button(
            frame,
            Rect::new(bx, btn_y, btn_clear_w, 1),
            " Clear ",
            false,
            hitmap,
            ClickTarget::SettingsClearKey,
        );
    }

    frame.render_widget(
        Paragraph::new(Span::styled(
            format!("Stored with 0600 permissions at {}", ctx.config_path.display()),
            Style::default().fg(MUTED).bg(SURFACE),
        )),
        key_rows[2],
    );

    // 2. Pacing & Rate Limiting Card
    let pace_card = Block::default()
        .title(Span::styled(
            " RATE LIMITING & DAEMON PACING (0 = UNLIMITED) ",
            Style::default().fg(MUTED),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let pi = pace_card.inner(rows[2]);
    frame.render_widget(pace_card, rows[2]);

    // Preset pills in top-right border
    let unlim_w = 13u16;
    let free_w = 13u16;
    if rows[2].width > unlim_w + free_w + 30 {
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

    let p_rows = Layout::vertical([
        Constraint::Length(4), // RPM / TPM / RPD
        Constraint::Length(3), // Interval / Concurrency + Save & Apply
    ])
    .split(pi.inner(Margin::new(1, 0)));

    let top_fields = Layout::horizontal([
        Constraint::Ratio(1, 3),
        Constraint::Ratio(1, 3),
        Constraint::Ratio(1, 3),
    ])
    .spacing(2)
    .split(p_rows[0]);

    for (rect, lbl, inp, field) in [
        (top_fields[0], "RPM Limit", &state.rpm_input, SettingsField::Rpm),
        (top_fields[1], "TPM Limit", &state.tpm_input, SettingsField::Tpm),
        (top_fields[2], "Daily RPD Limit", &state.rpd_input, SettingsField::Rpd),
    ] {
        frame.render_widget(
            Paragraph::new(Span::styled(lbl, Style::default().fg(TEXT_2).bg(SURFACE))),
            Rect::new(rect.x, rect.y, rect.width, 1),
        );
        if let Some(pos) = draw_input_box(
            frame,
            Rect::new(rect.x, rect.y + 1, rect.width, 3),
            inp,
            "0",
            state.settings_field == field,
            hitmap,
            ClickTarget::SettingsField(field),
        ) {
            cursor_pos = Some(pos);
        }
    }

    let bot_fields = Layout::horizontal([
        Constraint::Ratio(1, 3),
        Constraint::Ratio(1, 3),
        Constraint::Ratio(1, 3),
    ])
    .spacing(2)
    .split(p_rows[1]);

    for (rect, lbl, inp, field) in [
        (
            bot_fields[0],
            "Rescan Interval (s)",
            &state.interval_input,
            SettingsField::Interval,
        ),
        (
            bot_fields[1],
            "Concurrency (1..32)",
            &state.concurrency_input,
            SettingsField::Concurrency,
        ),
    ] {
        let r_in = Rect::new(rect.x, rect.y, rect.width, 3);
        let blk = Block::default()
            .title(Span::styled(format!(" {lbl} "), Style::default().fg(TEXT_2)))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if state.settings_field == field {
                ACCENT
            } else {
                BORDER_STRONG
            }))
            .style(Style::default().bg(ELEVATED));
        let inn = blk.inner(r_in);
        frame.render_widget(blk, r_in);
        hitmap.push(r_in, ClickTarget::SettingsField(field));
        if inn.width > 0 {
            let (vis, cur_x, _) = inp.visible_window(inn.width as usize);
            frame.render_widget(
                Paragraph::new(Span::styled(vis, Style::default().fg(TEXT).bg(ELEVATED))),
                inn,
            );
            if state.settings_field == field {
                cursor_pos = Some((
                    (inn.x + cur_x as u16).min(inn.right().saturating_sub(1)),
                    inn.y,
                ));
            }
        }
    }

    // Save & Apply button
    let save_rect = Rect::new(
        bot_fields[2].x,
        bot_fields[2].y + 1,
        16.min(bot_fields[2].width),
        1,
    );
    render_button(
        frame,
        save_rect,
        " Save & Apply ",
        true,
        hitmap,
        ClickTarget::SettingsSavePacing,
    );

    // 3. Environment & External Tools Card
    let env_card = Block::default()
        .title(Span::styled(" ENVIRONMENT & TOOLS ", Style::default().fg(MUTED)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE));
    let ei = env_card.inner(rows[3]);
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
            format!("{known}   "),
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
                    ctx.db_path.display().to_string(),
                    Style::default().fg(TEXT_2).bg(SURFACE),
                ),
            ]),
        ])
        .style(Style::default().bg(SURFACE)),
        ei.inner(Margin::new(1, 0)),
    );

    cursor_pos
}

fn draw_input_box(
    frame: &mut Frame,
    rect: Rect,
    input: &TextInput,
    placeholder: &str,
    focused: bool,
    hitmap: &mut HitMap,
    target: ClickTarget,
) -> Option<(u16, u16)> {
    let blk = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused { ACCENT } else { BORDER_STRONG }))
        .style(Style::default().bg(ELEVATED));
    let inner = blk.inner(rect);
    frame.render_widget(blk, rect);
    hitmap.push(rect, target);

    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    if input.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                placeholder,
                Style::default().fg(MUTED).bg(ELEVATED),
            )),
            inner,
        );
        focused.then_some((inner.x, inner.y))
    } else {
        let (vis, cur_x, _) = input.visible_window(inner.width as usize);
        frame.render_widget(
            Paragraph::new(Span::styled(vis, Style::default().fg(TEXT).bg(ELEVATED))),
            inner,
        );
        focused.then_some((
            (inner.x + cur_x as u16).min(inner.right().saturating_sub(1)),
            inner.y,
        ))
    }
}

fn draw_modal(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    hitmap: &mut HitMap,
) -> Option<(u16, u16)> {
    match &state.modal {
        Some(Modal::Help) => {
            let popup = centered_rect(area, 76, 18);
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

            let close_rect = Rect::new(popup.right().saturating_sub(10), popup.y, 9, 1);
            render_button(frame, close_rect, " Close ", true, hitmap, ClickTarget::ModalCancel);

            let cols = Layout::horizontal([Constraint::Percentage(52), Constraint::Percentage(48)])
                .spacing(2)
                .split(inner.inner(Margin::new(1, 1)));

            let row = |k: &'static str, d: &'static str| {
                Line::from(vec![
                    Span::styled(format!("{k:<14}"), Style::default().fg(ACCENT).bg(SURFACE)),
                    Span::styled(d, Style::default().fg(TEXT_2).bg(SURFACE)),
                ])
            };
            let kb_lines = vec![
                Line::from(Span::styled("KEYBOARD", Style::default().fg(TEXT).bg(SURFACE).add_modifier(Modifier::BOLD))),
                row("Alt+1..4", "Switch tabs (Search/Folders/Daemon/Settings)"),
                row("Enter", "Run Gemini search (1 call) / Open file"),
                row("↑ / ↓", "Move selection (live preview updates)"),
                row("PgUp / PgDn", "Scroll code/text preview or logs"),
                row("Tab / S-Tab", "Cycle file modality filter"),
                row("Ctrl+T", "Cycle Hybrid / Vector / Keyword mode"),
                row("Ctrl+G", "Toggle Files / Chunks grouping"),
                row("Ctrl+B", "Toggle Smart filter / All scores"),
                row("Ctrl+F", "Attach image/audio/video query"),
                row("Ctrl+E", "Expand preview full-width"),
                row("Ctrl+O / ^Y", "Open folder / Copy full path"),
                row("Ctrl+Q / Esc", "Quit (Esc closes modals / returns)"),
            ];
            let mouse_lines = vec![
                Line::from(Span::styled("MOUSE", Style::default().fg(TEXT).bg(SURFACE).add_modifier(Modifier::BOLD))),
                row("Click tab", "Switch workspace views"),
                row("Click pills", "Filter modality, mode, chunks, score"),
                row("Click row", "Select hit & update live preview"),
                row("Double-click", "Open selected file in default app"),
                row("Scroll wheel", "Scroll list, preview pane, or logs"),
                row("Drag divider", "Resize Results vs Preview split"),
                row("Click field", "Focus & place cursor in any input"),
                row("Bracket paste", "Paste API keys or paths cleanly"),
                Line::from(""),
                Line::from(Span::styled(
                    "Press Esc, F1, or click outside to close.",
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
                Constraint::Length(3), // path input
                Constraint::Min(3),    // clickable completion candidates
                Constraint::Length(1), // Confirm / Cancel buttons
            ])
            .spacing(1)
            .split(inner.inner(Margin::new(1, 0)));

            let cur = draw_input_box(
                frame,
                parts[0],
                input,
                "Type a path (supports ~ and Tab completion)…",
                true,
                hitmap,
                ClickTarget::ModalInput,
            );

            // Clickable completion rows
            let max_rows = parts[1].height as usize;
            if candidates.is_empty() {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "No matching entries in this directory.",
                        Style::default().fg(MUTED).bg(SURFACE),
                    )),
                    parts[1],
                );
            } else {
                for (i, cand) in candidates.iter().take(max_rows).enumerate() {
                    let sel = *selected_candidate == Some(i);
                    let is_dir = cand.ends_with('/');
                    let bg = if sel { SELECTED_BG } else { SURFACE };
                    let r = Rect::new(parts[1].x, parts[1].y + i as u16, parts[1].width, 1);
                    let icon = if is_dir { "▸ " } else { "· " };
                    let fg = if sel {
                        ACCENT
                    } else if is_dir {
                        TEXT
                    } else {
                        TEXT_2
                    };
                    frame.render_widget(
                        Paragraph::new(Line::from(vec![
                            Span::styled(icon, Style::default().fg(if is_dir { ACCENT } else { MUTED }).bg(bg)),
                            Span::styled(
                                truncate_middle(cand, parts[1].width.saturating_sub(3) as usize),
                                Style::default().fg(fg).bg(bg),
                            ),
                        ]))
                        .style(Style::default().bg(bg)),
                        r,
                    );
                    hitmap.push(r, ClickTarget::ModalCandidate(i));
                }
            }

            // Bottom buttons
            let confirm_lbl = match kind {
                PathPickerKind::WatchFolder => " Add Folder ↵ ",
                PathPickerKind::MediaAttachment => " Attach ↵ ",
            };
            let cw = confirm_lbl.chars().count() as u16;
            let cancel_w = 10u16;
            let confirm_rect = Rect::new(parts[2].right().saturating_sub(cw), parts[2].y, cw, 1);
            let cancel_rect = Rect::new(
                confirm_rect.x.saturating_sub(cancel_w + 1),
                parts[2].y,
                cancel_w,
                1,
            );
            render_button(frame, cancel_rect, " Cancel ", false, hitmap, ClickTarget::ModalCancel);
            render_button(frame, confirm_rect, confirm_lbl, true, hitmap, ClickTarget::ModalConfirm);

            frame.render_widget(
                Paragraph::new(Span::styled(
                    "Tab complete · Click folder to browse · Enter confirm",
                    Style::default().fg(MUTED).bg(SURFACE),
                )),
                Rect::new(parts[2].x, parts[2].y, cancel_rect.x.saturating_sub(parts[2].x + 1), 1),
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

    let key = |k: &'static str| Span::styled(k, Style::default().fg(TEXT).bg(SURFACE));
    let lbl = |l: &'static str| Span::styled(l, Style::default().fg(MUTED).bg(SURFACE));

    let hints = match state.tab {
        AppTab::Search => Line::from(vec![
            Span::styled(" ", Style::default().bg(SURFACE)),
            key("↵"),
            lbl(" search/open  "),
            key("↑↓"),
            lbl(" select  "),
            key("PgUp/Dn"),
            lbl(" preview  "),
            key("Tab"),
            lbl(" kind  "),
            key("^T"),
            lbl(" mode  "),
            key("^F"),
            lbl(" media  "),
            key("^E"),
            lbl(" expand  "),
            key("F1"),
            lbl(" help"),
        ]),
        AppTab::Folders => Line::from(vec![
            Span::styled(" ", Style::default().bg(SURFACE)),
            key("a"),
            lbl(" add folder  "),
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
            lbl(" next field  "),
            key("Enter"),
            lbl(" save  "),
            key("^R"),
            lbl(" show/hide key  "),
            key("Alt+1–4"),
            lbl(" tabs  "),
            key("^Q"),
            lbl(" quit"),
        ]),
    };
    frame.render_widget(Paragraph::new(hints).style(Style::default().bg(SURFACE)), bar);

    if let Some((msg, is_err)) = state.active_toast() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!("{msg} "),
                Style::default()
                    .fg(if is_err { STATUS_WARN } else { ACCENT })
                    .bg(SURFACE),
            ))
            .alignment(Alignment::Right),
            bar,
        );
    } else if state.tab == AppTab::Search && !state.hits.is_empty() {
        let tag = if state.is_semantic_current() {
            "semantic"
        } else {
            "offline"
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!("{} results ({tag}) ", state.hits.len()),
                Style::default().fg(MUTED).bg(SURFACE),
            ))
            .alignment(Alignment::Right),
            bar,
        );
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
