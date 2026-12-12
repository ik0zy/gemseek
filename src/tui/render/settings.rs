use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{
    ACCENT, BG_FIELD, BG_SELECTED, BORDER, MUTED, RenderCtx, STATUS_OK, TEXT, TEXT_2,
    render_action, rounded_block, truncate_chars, truncate_middle,
};
use crate::desktop::key_source_label;
use crate::tui::input::TextInput;
use crate::tui::state::{ClickTarget, HitMap, SettingsField, TuiState};

pub(super) fn draw_inline_field(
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

pub(super) fn draw_settings_tab(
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
                    &format!(
                        "Stored with 0600 permissions at {}",
                        ctx.config_path.display()
                    ),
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
        render_action(
            frame,
            f_rect,
            " Free Tier ",
            false,
            hitmap,
            ClickTarget::SettingsPresetFree,
        );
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
            (
                top_cols[0],
                "RPM Limit",
                &state.rpm_input,
                SettingsField::Rpm,
            ),
            (
                top_cols[1],
                "TPM Limit",
                &state.tpm_input,
                SettingsField::Tpm,
            ),
            (
                top_cols[2],
                "Daily RPD Limit",
                &state.rpd_input,
                SettingsField::Rpd,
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
                    truncate_middle(
                        &ctx.db_path.display().to_string(),
                        ei.width.saturating_sub(11) as usize,
                    ),
                    Style::default().fg(TEXT_2),
                ),
            ]),
        ]),
        ei,
    );

    cursor_pos
}
