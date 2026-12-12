use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use super::settings::draw_inline_field;
use super::{
    ACCENT, ACCENT_SOFT, BG_MODAL, BG_SELECTED, BORDER, MUTED, TEXT, TEXT_2, centered_rect,
    render_action, truncate_chars, truncate_middle,
};
use crate::tui::state::{ClickTarget, HitMap, Modal, PathPickerKind, TuiState};

pub(super) fn draw_modal(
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
                    Style::default()
                        .fg(ACCENT_SOFT)
                        .add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT))
                .style(Style::default().bg(BG_MODAL));
            let inner = blk.inner(popup);
            frame.render_widget(blk, popup);

            let close_rect = Rect::new(popup.right().saturating_sub(9), popup.y, 7, 1);
            render_action(
                frame,
                close_rect,
                " Close ",
                true,
                hitmap,
                ClickTarget::ModalCancel,
            );

            let cols = Layout::horizontal([Constraint::Percentage(52), Constraint::Percentage(48)])
                .spacing(1)
                .split(inner.inner(Margin::new(1, 0)));

            let row = |k: &'static str, d: &'static str| {
                Line::from(vec![
                    Span::styled(
                        format!("{k:<12} "),
                        Style::default().fg(ACCENT).bg(BG_MODAL),
                    ),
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
            frame.render_widget(
                Paragraph::new(kb_lines).style(Style::default().bg(BG_MODAL)),
                cols[0],
            );
            frame.render_widget(
                Paragraph::new(mouse_lines).style(Style::default().bg(BG_MODAL)),
                cols[1],
            );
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
                    Style::default()
                        .fg(ACCENT_SOFT)
                        .add_modifier(Modifier::BOLD),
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
            render_action(
                frame,
                cancel_rect,
                "Cancel",
                false,
                hitmap,
                ClickTarget::ModalCancel,
            );
            render_action(
                frame,
                confirm_rect,
                confirm_lbl,
                true,
                hitmap,
                ClickTarget::ModalConfirm,
            );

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
