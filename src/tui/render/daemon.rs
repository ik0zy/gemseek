use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{
    ACCENT, MUTED, STATUS_ERR, STATUS_OK, STATUS_WARN, TEXT, TEXT_2, daemon_dot_color, plural,
    render_action, rounded_block, truncate_chars, truncate_middle, wide_bar,
};
use crate::desktop::{format_eta, format_eta_long, format_relative_age};
use crate::tui::state::{ClickTarget, HitMap, TuiState};

pub(super) fn draw_daemon_tab(
    frame: &mut Frame,
    area: Rect,
    state: &TuiState,
    hitmap: &mut HitMap,
) {
    let inner = area.inner(Margin::new(1, 0));
    if inner.width < 24 || inner.height < 10 {
        return;
    }

    let Some(snap) = &state.snapshot else {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "Loading daemon status…",
                Style::default().fg(MUTED),
            )),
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
        if snap.systemd_installed {
            "Uninst Svc"
        } else {
            "Inst Svc"
        }
    } else if snap.systemd_installed {
        "Uninstall Service"
    } else {
        "Install Service"
    };
    let start_lbl = if d.running {
        " ↻ Restart "
    } else {
        " ▸ Start "
    };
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
            render_action(
                frame,
                Rect::new(rx, top_cols[1].y, w, 1),
                lbl,
                prim,
                hitmap,
                tgt,
            );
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
    let rpd_col = if rpd_ratio >= 0.92 {
        STATUS_WARN
    } else {
        ACCENT
    };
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
                truncate_chars(
                    &rpd_right,
                    max_line_w.saturating_sub(rpd_left.chars().count()),
                ),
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
            Paragraph::new(Span::styled(
                "No daemon logs yet.",
                Style::default().fg(MUTED),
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
                    Style::default().fg(col),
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
            Paragraph::new(styled_logs).scroll((scroll_y, 0)),
            logs_inner.inner(Margin::new(1, 0)),
        );
    }
}
