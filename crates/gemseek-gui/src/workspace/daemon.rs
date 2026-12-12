use std::time::{SystemTime, UNIX_EPOCH};

use gemseek::desktop::format_eta;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use super::WorkspaceView;
use crate::state::{
    DaemonControl, format_eta_long, format_relative_age, invalidate_progress_cache,
};
use crate::theme::{
    ACCENT, ACCENT_HOVER, ACCENT_TEXT, ACCENT_TINT, BG_CARD, BG_HOVER, BG_INPUT, BORDER, FONT_MONO,
    STATUS_ERR, STATUS_OK, STATUS_WARN, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, c,
    daemon_status_color, progress_bar, section_heading, status_dot,
};

impl WorkspaceView {
    pub(super) fn render_daemon_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut page = div()
            .size_full()
            .p(px(28.0))
            .flex()
            .flex_col()
            .items_center();

        let mut inner = div()
            .w_full()
            .max_w(px(900.0))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(20.0));

        let Some(snap) = &self.snapshot else {
            return page
                .child(
                    div()
                        .text_color(c(TEXT_MUTED))
                        .child("Loading daemon status…"),
                )
                .into_any_element();
        };
        let d = &snap.daemon;
        let dot_col = daemon_status_color(d.running, &d.state);
        let run_label = if d.running {
            format!("{} (pid {})", d.state, d.pid.unwrap_or(0))
        } else {
            d.state.clone()
        };

        // Header + controls
        inner = inner.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .child(status_dot(dot_col))
                                .child(
                                    div()
                                        .text_size(px(19.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c(TEXT_PRIMARY))
                                        .child(format!("Daemon · {run_label}")),
                                ),
                        )
                        .child(div().text_size(px(12.5)).text_color(c(TEXT_MUTED)).child({
                            let scan_s = d
                                .last_scan_at
                                .map(|ts| format!(" · last scan {}", format_relative_age(ts)))
                                .unwrap_or_default();
                            format!(
                                "{} RPM · {} TPM · {} RPD · conc {}{scan_s}",
                                d.rpm_limit, d.tpm_limit, d.rpd_limit, d.concurrency
                            )
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("btn-d-start")
                                .px(px(14.0))
                                .py(px(7.0))
                                .rounded(px(8.0))
                                .bg(c(ACCENT))
                                .hover(|s| s.bg(c(ACCENT_HOVER)))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(TEXT_PRIMARY))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_daemon_action(DaemonControl::StartOrRestart, cx);
                                }))
                                .child(if d.running { "Restart" } else { "Start" }),
                        )
                        .child(
                            div()
                                .id("btn-d-stop")
                                .px(px(13.0))
                                .py(px(7.0))
                                .rounded(px(8.0))
                                .bg(c(BG_CARD))
                                .hover(|s| s.bg(c(BG_HOVER)))
                                .text_size(px(12.5))
                                .text_color(c(TEXT_SECONDARY))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_daemon_action(DaemonControl::Stop, cx);
                                }))
                                .child("Stop"),
                        )
                        .child(
                            div()
                                .id("btn-d-svc")
                                .px(px(13.0))
                                .py(px(7.0))
                                .rounded(px(8.0))
                                .bg(c(BG_CARD))
                                .hover(|s| s.bg(c(BG_HOVER)))
                                .text_size(px(12.5))
                                .text_color(c(TEXT_SECONDARY))
                                .cursor_pointer()
                                .on_click(cx.listener({
                                    let installed = snap.systemd_installed;
                                    move |this, _, _, cx| {
                                        let act = if installed {
                                            DaemonControl::UninstallService
                                        } else {
                                            DaemonControl::InstallService
                                        };
                                        this.run_daemon_action(act, cx);
                                    }
                                }))
                                .child(if snap.systemd_installed {
                                    "Uninstall Service"
                                } else {
                                    "Install Service"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-d-refresh")
                                .px(px(12.0))
                                .py(px(7.0))
                                .rounded(px(8.0))
                                .bg(c(BG_CARD))
                                .hover(|s| s.bg(c(BG_HOVER)))
                                .text_size(px(12.5))
                                .text_color(c(TEXT_SECONDARY))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    invalidate_progress_cache();
                                    this.refresh_snapshot(cx);
                                }))
                                .child("Refresh"),
                        ),
                ),
        );

        // Progress & quota telemetry card
        let rpd_ratio = if d.rpd_limit > 0 {
            d.daily_calls_count as f32 / d.rpd_limit as f32
        } else {
            0.0
        };
        let mut metrics = div()
            .w_full()
            .p(px(18.0))
            .rounded(px(12.0))
            .bg(c(BG_CARD))
            .border_1()
            .border_color(c(BORDER))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(13.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c(TEXT_PRIMARY))
                                    .child(format!(
                                        "Daily API Calls ({} PT): {} / {}",
                                        d.daily_calls_date, d.daily_calls_count, d.rpd_limit
                                    )),
                            )
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_size(px(12.0))
                                    .text_color(c(TEXT_MUTED))
                                    .child(format!(
                                        "{} tokens · {} pending",
                                        snap.status.total_tokens, d.pending_cached_chunks
                                    )),
                            ),
                    )
                    .child(progress_bar(
                        rpd_ratio,
                        if rpd_ratio >= 0.95 {
                            STATUS_WARN
                        } else {
                            ACCENT
                        },
                    )),
            );

        if !d.watch_roots.is_empty() && !snap.progress.limited_by.is_empty() {
            let p = &snap.progress;
            let done = p.remaining_chunks == 0;
            let col = if done { STATUS_OK } else { ACCENT };
            let eta_s = if done {
                "Up to date".to_string()
            } else {
                format!("Est. ~{} ({})", format_eta_long(p.eta_secs), p.limited_by)
            };
            metrics = metrics.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(13.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c(TEXT_PRIMARY))
                                    .child(format!(
                                        "All Watched Folders: {:.1}% ({}/{} files · {} chunks left)",
                                        p.percent,
                                        p.indexed_files,
                                        p.total_files,
                                        p.remaining_chunks
                                    )),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(if done { STATUS_OK } else { ACCENT_TEXT }))
                                    .child(eta_s),
                            ),
                    )
                    .child(progress_bar(p.percent / 100.0, col)),
            );
        }

        if let Some(file) = &d.current_file {
            let (cur, tot) = (
                d.current_chunk.unwrap_or(0),
                d.current_file_chunks.unwrap_or(0),
            );
            let file_ratio = if tot > 0 {
                cur as f32 / tot as f32
            } else {
                0.0
            };
            metrics = metrics.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(12.5))
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_color(c(TEXT_SECONDARY))
                                    .child(format!("Current file: {file}")),
                            )
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_color(c(STATUS_OK))
                                    .child(format!("{cur} / {tot} chunks")),
                            ),
                    )
                    .child(progress_bar(file_ratio, STATUS_OK)),
            );
        }

        if let Some(resume_at) = d.resume_at {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|t| t.as_secs() as i64)
                .unwrap_or(0);
            if resume_at > now {
                let reason = d.pause_reason.as_deref().unwrap_or("rate limit");
                metrics =
                    metrics.child(div().text_size(px(12.5)).text_color(c(STATUS_WARN)).child(
                        format!("Resumes in {} — {reason}", format_eta(resume_at - now)),
                    ));
            }
        }

        if let Some(err) = d.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
            metrics = metrics.child(
                div()
                    .text_size(px(12.5))
                    .text_color(c(STATUS_ERR))
                    .child(format!("Last error: {err}")),
            );
        }

        inner = inner.child(metrics);

        // Recessed monospace log viewer
        let mut logs = div()
            .id("ws-logs-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .p(px(14.0))
            .rounded(px(10.0))
            .bg(c(BG_INPUT))
            .border_1()
            .border_color(c(BORDER))
            .font_family(FONT_MONO)
            .overflow_y_scroll()
            .track_scroll(&self.logs_scroll)
            .flex()
            .flex_col()
            .gap(px(4.0));

        if snap.log_lines.is_empty() {
            logs = logs.child(
                div()
                    .text_size(px(12.0))
                    .text_color(c(TEXT_MUTED))
                    .child("No daemon logs yet."),
            );
        } else {
            for line in &snap.log_lines {
                let col = if line.contains("ERROR")
                    || line.contains("failed")
                    || line.contains("error:")
                {
                    STATUS_ERR
                } else if line.contains("paused") || line.contains("WARN") || line.contains("quota")
                {
                    STATUS_WARN
                } else if line.contains("indexed") || line.contains("resumed") {
                    STATUS_OK
                } else {
                    TEXT_SECONDARY
                };
                logs = logs.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c(col))
                        .child(line.clone()),
                );
            }
        }

        inner = inner.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(section_heading(
                            "Recent Daemon Logs (auto-refreshes every 3s)",
                        ))
                        .child(
                            div()
                                .id("btn-d-follow")
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .bg(if self.logs_follow {
                                    c(ACCENT_TINT)
                                } else {
                                    c(BG_CARD)
                                })
                                .hover(|s| s.bg(c(BG_HOVER)))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if self.logs_follow {
                                    c(ACCENT_TEXT)
                                } else {
                                    c(TEXT_SECONDARY)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.logs_follow = !this.logs_follow;
                                    if this.logs_follow
                                        && let Some(s) = &this.snapshot
                                        && !s.log_lines.is_empty()
                                    {
                                        this.logs_scroll.scroll_to_item(s.log_lines.len() - 1);
                                    }
                                    cx.notify();
                                }))
                                .child(if self.logs_follow {
                                    "Follow: ON"
                                } else {
                                    "Follow: OFF"
                                }),
                        ),
                )
                .child(logs),
        );

        page = page.child(inner);
        page.into_any_element()
    }
}
