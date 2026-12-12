//! Native Yazi / Television / Helix-inspired Ratatui renderer for `gemseek tui`.
//! Uses `Color::Reset` so it blends seamlessly with the user's native terminal background,
//! smooth `BorderType::Rounded` (`╭─╮╰─╯`) panes, crisp Adwaita Sky Blue accents, subtle
//! per-modality colors, and full mouse click / wheel / drag hit-testing via [`HitMap`].

use std::path::Path;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::desktop::AppTab;
use crate::tui::state::{ClickTarget, HitMap, TuiState};
use crate::types::FileKind;

mod daemon;
mod folders;
mod modals;
mod search;
mod settings;

// Native-harmonized Adwaita Blue / modern terminal palette (transparent `Color::Reset` canvas!)
pub(super) const BG_TRANSPARENT: Color = Color::Reset;
pub(super) const BG_SELECTED: Color = Color::Rgb(0x22, 0x32, 0x48);
pub(super) const BG_FIELD: Color = Color::Rgb(0x22, 0x25, 0x2C);
pub(super) const BG_MODAL: Color = Color::Rgb(0x1E, 0x20, 0x26);
pub(super) const BORDER: Color = Color::Rgb(0x42, 0x48, 0x54);
pub(super) const ACCENT: Color = Color::Rgb(0x62, 0xA0, 0xEA);
pub(super) const ACCENT_SOFT: Color = Color::Rgb(0x99, 0xC1, 0xF1);
pub(super) const TEXT: Color = Color::Reset;
pub(super) const TEXT_2: Color = Color::Rgb(0xAB, 0xB2, 0xBF);
pub(super) const MUTED: Color = Color::Rgb(0x6B, 0x73, 0x82);
pub(super) const STATUS_OK: Color = Color::Rgb(0x57, 0xE3, 0x89);
pub(super) const STATUS_WARN: Color = Color::Rgb(0xF5, 0xC2, 0x11);
pub(super) const STATUS_ERR: Color = Color::Rgb(0xF6, 0x61, 0x51);

pub(super) fn kind_color(kind: FileKind) -> Color {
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
        AppTab::Search => {
            cursor_pos = search::draw_search_tab(frame, rows[1], state, hitmap, ctx.spin)
        }
        AppTab::Folders => folders::draw_folders_tab(frame, rows[1], state, hitmap),
        AppTab::Daemon => daemon::draw_daemon_tab(frame, rows[1], state, hitmap),
        AppTab::Settings => {
            cursor_pos = settings::draw_settings_tab(frame, rows[1], state, hitmap, ctx)
        }
    }

    draw_footer(frame, rows[2], state);

    if state.modal.is_some() {
        hitmap.push(area, ClickTarget::ModalBackdrop);
        cursor_pos = modals::draw_modal(frame, area, state, hitmap);
    }

    if let Some((cx, cy)) = cursor_pos {
        frame.set_cursor_position((cx, cy));
    }
}

pub(super) fn rounded_block(title: impl Into<String>, focused: bool) -> Block<'static> {
    let border_col = if focused { ACCENT } else { BORDER };
    let title_col = if focused { ACCENT_SOFT } else { MUTED };
    Block::default()
        .title(Span::styled(
            format!(" {} ", title.into()),
            Style::default().fg(title_col).add_modifier(if focused {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_col))
}

pub(super) fn daemon_dot_color(running: bool, state: &str) -> Color {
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
pub(super) fn render_action(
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
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(x, area.y, brand_w, 1),
        );
        x += brand_w + 2;
    }

    // Quiet right actions: `?` and `×`
    let quit_rect = Rect::new(area.right().saturating_sub(3), area.y, 2, 1);
    let help_rect = Rect::new(quit_rect.x.saturating_sub(3), area.y, 2, 1);
    render_action(
        frame,
        help_rect,
        "?",
        false,
        hitmap,
        ClickTarget::ToggleHelp,
    );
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

fn draw_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    let right_badge: Option<(String, Color)> = if let Some((msg, is_err)) = state.active_toast() {
        Some((
            format!(" {msg} "),
            if is_err { STATUS_WARN } else { ACCENT_SOFT },
        ))
    } else if state.tab == AppTab::Search && !state.hits.is_empty() {
        let tag = if state.is_semantic_current() {
            "semantic"
        } else {
            "offline"
        };
        Some((
            format!(
                " {} ({tag}) ",
                plural(state.hits.len(), "result", "results")
            ),
            MUTED,
        ))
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

pub(super) fn split_rel(rel: &str) -> (String, String) {
    match rel.rsplit_once('/') {
        Some((dir, name)) => (name.to_string(), dir.to_string()),
        None => (rel.to_string(), String::new()),
    }
}

pub(super) fn plural(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("{n} {singular}")
    } else {
        format!("{n} {plural}")
    }
}

pub(super) fn centered_rect(area: Rect, max_w: u16, max_h: u16) -> Rect {
    let w = max_w
        .min(area.width.saturating_sub(4))
        .max(20.min(area.width));
    let h = max_h
        .min(area.height.saturating_sub(2))
        .max(8.min(area.height));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

pub(super) fn wide_bar(ratio: f32, width: usize) -> String {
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

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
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

pub(super) fn truncate_middle(s: &str, max_chars: usize) -> String {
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
