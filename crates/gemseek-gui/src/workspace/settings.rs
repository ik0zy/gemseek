use gemseek::config::{DEFAULT_RPD_LIMIT, DEFAULT_RPM_LIMIT, DEFAULT_TPM_LIMIT};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use super::{ActiveField, WorkspaceView};
use crate::state::key_source_label;
use crate::text_input::TextBuffer;
use crate::theme::{
    ACCENT, ACCENT_HOVER, BG_CARD, BG_ELEVATED, BG_HOVER, BG_INPUT, BORDER, CLOSE_HOVER, FONT_MONO,
    STATUS_OK, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, c, section_heading, status_dot,
};

impl WorkspaceView {
    pub(super) fn render_settings_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut inner = div()
            .w_full()
            .max_w(px(780.0))
            .flex_shrink_0()
            .pb(px(16.0))
            .flex()
            .flex_col()
            .gap(px(22.0));

        let (key_status, tools) = match &self.snapshot {
            Some(s) => {
                let k = match &s.status.api_key_masked {
                    Some(m) => format!("{m} ({})", key_source_label(s.status.api_key_source)),
                    None => "Not configured".into(),
                };
                (k, s.status.detected_tools.clone())
            }
            None => ("Unknown".into(), Vec::new()),
        };

        inner = inner.child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(TEXT_PRIMARY))
                        .child("Settings"),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(c(TEXT_MUTED))
                        .child("Click any field or press Tab to edit, Enter to save."),
                ),
        );

        // API Key preference card
        inner = inner.child(
            div()
                .w_full()
                .p(px(20.0))
                .rounded(px(12.0))
                .bg(c(BG_CARD))
                .border_1()
                .border_color(c(BORDER))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(section_heading("Gemini API Key"))
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .text_size(px(12.5))
                        .text_color(c(TEXT_SECONDARY))
                        .child(format!("Active: {key_status}")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("field-api-key")
                                .flex_1()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.active_field = ActiveField::ApiKey;
                                    cx.notify();
                                }))
                                .child(self.api_key_input.render_field(
                                    "Paste Gemini API key (Ctrl+V)…",
                                    self.active_field == ActiveField::ApiKey,
                                )),
                        )
                        .child(
                            div()
                                .id("btn-reveal-key")
                                .px(px(12.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(c(BG_ELEVATED))
                                .hover(|s| s.bg(c(BG_HOVER)))
                                .text_size(px(12.5))
                                .text_color(c(TEXT_SECONDARY))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.api_key_input.toggle_reveal();
                                    cx.notify();
                                }))
                                .child(if self.api_key_input.is_masked_hidden() {
                                    "Show"
                                } else {
                                    "Hide"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-save-key")
                                .px(px(14.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(c(ACCENT))
                                .hover(|s| s.bg(c(ACCENT_HOVER)))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(TEXT_PRIMARY))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_key_action(cx);
                                }))
                                .child("Save Key"),
                        )
                        .child(
                            div()
                                .id("btn-clear-key")
                                .px(px(12.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(c(BG_ELEVATED))
                                .hover(|s| s.bg(c(CLOSE_HOVER)).text_color(c(TEXT_PRIMARY)))
                                .text_size(px(12.5))
                                .text_color(c(TEXT_SECONDARY))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_key_action(cx);
                                }))
                                .child("Clear"),
                        ),
                )
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .text_size(px(11.5))
                        .text_color(c(TEXT_MUTED))
                        .child(format!(
                            "Stored locally with 0600 permissions at {}",
                            self.config_path.display()
                        )),
                ),
        );

        // Rate limiting & pacing preference card
        let labeled_field = |id: &'static str,
                             label: &'static str,
                             buf: &TextBuffer,
                             field: ActiveField,
                             cx: &mut Context<Self>| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(c(TEXT_SECONDARY))
                        .child(label),
                )
                .child(
                    div()
                        .id(id)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.active_field = field;
                            cx.notify();
                        }))
                        .child(buf.render_field("0", self.active_field == field)),
                )
        };

        inner = inner.child(
            div()
                .w_full()
                .p(px(20.0))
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
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(section_heading(
                            "Rate Limiting & Daemon Pacing (0 = Unlimited)",
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("btn-preset-free")
                                        .px(px(10.0))
                                        .py(px(4.0))
                                        .rounded(px(6.0))
                                        .bg(c(BG_ELEVATED))
                                        .hover(|s| s.bg(c(BG_HOVER)))
                                        .text_size(px(11.5))
                                        .text_color(c(TEXT_SECONDARY))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.rpm_input.set(DEFAULT_RPM_LIMIT.to_string());
                                            this.tpm_input.set(DEFAULT_TPM_LIMIT.to_string());
                                            this.rpd_input.set(DEFAULT_RPD_LIMIT.to_string());
                                            this.settings_dirty = true;
                                            this.set_banner(
                                                "Loaded Free Tier defaults — click Save & Apply.",
                                                false,
                                            );
                                            cx.notify();
                                        }))
                                        .child("Free Tier"),
                                )
                                .child(
                                    div()
                                        .id("btn-preset-unlim")
                                        .px(px(10.0))
                                        .py(px(4.0))
                                        .rounded(px(6.0))
                                        .bg(c(BG_ELEVATED))
                                        .hover(|s| s.bg(c(BG_HOVER)))
                                        .text_size(px(11.5))
                                        .text_color(c(TEXT_SECONDARY))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.rpm_input.set("0");
                                            this.tpm_input.set("0");
                                            this.rpd_input.set("0");
                                            this.settings_dirty = true;
                                            this.set_banner(
                                                "Loaded Unlimited (0/0/0) — click Save & Apply.",
                                                false,
                                            );
                                            cx.notify();
                                        }))
                                        .child("Unlimited"),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(14.0))
                        .child(labeled_field(
                            "field-rpm",
                            "RPM Limit",
                            &self.rpm_input,
                            ActiveField::Rpm,
                            cx,
                        ))
                        .child(labeled_field(
                            "field-tpm",
                            "TPM Limit",
                            &self.tpm_input,
                            ActiveField::Tpm,
                            cx,
                        ))
                        .child(labeled_field(
                            "field-rpd",
                            "Daily RPD Limit",
                            &self.rpd_input,
                            ActiveField::Rpd,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(14.0))
                        .child(labeled_field(
                            "field-int",
                            "Rescan Interval (secs)",
                            &self.interval_input,
                            ActiveField::Interval,
                            cx,
                        ))
                        .child(labeled_field(
                            "field-conc",
                            "Concurrency (1..32)",
                            &self.concurrency_input,
                            ActiveField::Concurrency,
                            cx,
                        )),
                )
                .child(
                    div().flex().flex_row().justify_end().child(
                        div()
                            .id("btn-save-pacing")
                            .px(px(16.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .bg(c(ACCENT))
                            .hover(|s| s.bg(c(ACCENT_HOVER)))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(TEXT_PRIMARY))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_pacing_action(cx);
                            }))
                            .child("Save & Apply"),
                    ),
                ),
        );

        // Environment & tools card
        let mut tool_row = div().flex().flex_row().items_center().gap(px(8.0));
        for known in ["ffmpeg", "ffprobe", "soffice", "magick", "heif-convert"] {
            let present = tools.iter().any(|t| t == known);
            tool_row = tool_row.child(
                div()
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(c(BG_INPUT))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(status_dot(if present { STATUS_OK } else { TEXT_MUTED }))
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(11.5))
                            .text_color(if present {
                                c(TEXT_SECONDARY)
                            } else {
                                c(TEXT_MUTED)
                            })
                            .child(known),
                    ),
            );
        }

        inner =
            inner.child(
                div()
                    .w_full()
                    .p(px(20.0))
                    .rounded(px(12.0))
                    .bg(c(BG_CARD))
                    .border_1()
                    .border_color(c(BORDER))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(section_heading("Environment & Shortcuts"))
                    .child(tool_row)
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(12.0))
                            .text_color(c(TEXT_SECONDARY))
                            .child(format!("Database: {}", self.db_path.display())),
                    )
                    .child(div().text_size(px(12.0)).text_color(c(TEXT_MUTED)).child(
                        "Quick Launcher: Alt+Space (gemseek-gui --launcher) · Fullscreen: F11",
                    )),
            );

        div()
            .id("ws-settings-scroll")
            .size_full()
            .p(px(28.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .child(inner)
            .into_any_element()
    }
}
