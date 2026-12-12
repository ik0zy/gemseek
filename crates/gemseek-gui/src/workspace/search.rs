use std::path::Path;
use std::time::{Duration, Instant};

use gemseek::desktop::{next_mode, score_label};
use gemseek::types::{FileKind, SearchMode};
use gpui::{
    AnyElement, ClipboardItem, Context, FontWeight, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, StatefulInteractiveElement, Styled, StyledImage, div, img, px,
};

use super::WorkspaceView;
use crate::state::{open_existing_parent_folder, open_existing_path};
use crate::theme::{
    ACCENT, ACCENT_HOVER, ACCENT_TEXT, ACCENT_TINT, BG_CARD, BG_ELEVATED, BG_HOVER, BG_INPUT,
    BG_SELECTED, BG_WINDOW, BORDER, BORDER_STRONG, FONT_MONO, TEXT_MUTED, TEXT_PRIMARY,
    TEXT_SECONDARY, c, hairline_h, hairline_v, kind_badge, kind_dot, split_rel_path,
};

const DOUBLE_CLICK_MS: u64 = 450;

impl WorkspaceView {
    pub(super) fn render_search_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        // 1. Sleek single recessed search well + borderless segmented filter strip
        let mut input_well = div()
            .w_full()
            .h(px(44.0))
            .px(px(14.0))
            .rounded(px(10.0))
            .bg(c(BG_INPUT))
            .border_1()
            .border_color(if self.searching {
                c(ACCENT)
            } else {
                c(BORDER_STRONG)
            })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(ACCENT_TEXT))
                    .child("›"),
            )
            .child(self.query.render_inline(
                "Search files, code, lyrics, quotes, concepts… (Enter for Gemini)",
                true,
                14.5,
            ));

        if let Some(att) = &self.media {
            input_well = input_well.child(
                div()
                    .id("ws-clear-media")
                    .px(px(9.0))
                    .py(px(3.5))
                    .rounded(px(6.0))
                    .bg(c(ACCENT_TINT))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(ACCENT_TEXT))
                    .cursor_pointer()
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.media = None;
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child(format!("{} ×", att.short_label())),
            );
        }

        if !self.query.is_empty() {
            input_well = input_well.child(
                div()
                    .id("ws-clear-query")
                    .w(px(24.0))
                    .h(px(24.0))
                    .rounded_full()
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(14.0))
                    .text_color(c(TEXT_MUTED))
                    .cursor_pointer()
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.query.clear();
                        this.media = None;
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child("×"),
            );
        }

        if self.searching {
            input_well = input_well.child(
                div()
                    .px(px(10.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(ACCENT_TEXT))
                    .flex_shrink_0()
                    .child("Searching…"),
            );
        } else {
            let btn_lbl = if self.mode == SearchMode::Keyword && self.media.is_none() {
                "Filter"
            } else {
                "Search"
            };
            input_well = input_well.child(
                div()
                    .id("ws-run-search")
                    .px(px(14.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(c(ACCENT))
                    .hover(|s| s.bg(c(ACCENT_HOVER)))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(TEXT_PRIMARY))
                    .cursor_pointer()
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_semantic_search(cx);
                    }))
                    .child(btn_lbl),
            );
        }

        // Borderless clean modality tabs + quiet right toggles (zero 12-box clutter!)
        let mut kind_tabs = div().flex().flex_row().items_center().gap(px(2.0));
        let kind_opts: [(Option<FileKind>, &'static str); 8] = [
            (None, "All"),
            (Some(FileKind::Text), "Text"),
            (Some(FileKind::Code), "Code"),
            (Some(FileKind::Doc), "Docs"),
            (Some(FileKind::Pdf), "PDF"),
            (Some(FileKind::Image), "Images"),
            (Some(FileKind::Audio), "Audio"),
            (Some(FileKind::Video), "Video"),
        ];
        for (i, (opt, lbl)) in kind_opts.into_iter().enumerate() {
            let active = self.kind == opt;
            kind_tabs = kind_tabs.child(
                div()
                    .id(("ws-kind", i))
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(if active { c(ACCENT_TINT) } else { c(BG_WINDOW) })
                    .hover(move |s| {
                        if active {
                            s.bg(c(ACCENT_TINT))
                        } else {
                            s.bg(c(BG_CARD))
                        }
                    })
                    .text_size(px(12.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active {
                        c(ACCENT_TEXT)
                    } else {
                        c(TEXT_MUTED)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.kind = opt;
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child(lbl),
            );
        }

        let controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("ws-btn-media")
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(if self.media.is_some() {
                        c(ACCENT_TINT)
                    } else {
                        c(BG_CARD)
                    })
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .text_size(px(12.0))
                    .text_color(if self.media.is_some() {
                        c(ACCENT_TEXT)
                    } else {
                        c(TEXT_SECONDARY)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_media_attachment(cx);
                    }))
                    .child("+ Media"),
            )
            .child(
                div()
                    .id("ws-btn-chunks")
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(if self.chunks_mode {
                        c(ACCENT_TINT)
                    } else {
                        c(BG_CARD)
                    })
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .text_size(px(12.0))
                    .text_color(if self.chunks_mode {
                        c(ACCENT_TEXT)
                    } else {
                        c(TEXT_SECONDARY)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.chunks_mode = !this.chunks_mode;
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child(if self.chunks_mode { "Chunks" } else { "Files" }),
            )
            .child(
                div()
                    .id("ws-btn-broad")
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(if self.broad_scores {
                        c(ACCENT_TINT)
                    } else {
                        c(BG_CARD)
                    })
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .text_size(px(12.0))
                    .text_color(if self.broad_scores {
                        c(ACCENT_TEXT)
                    } else {
                        c(TEXT_SECONDARY)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.broad_scores = !this.broad_scores;
                        this.semantic_key = None;
                        this.set_banner(
                            if this.broad_scores {
                                "Score filter: All Scores (min-score 0)"
                            } else {
                                "Score filter: Smart"
                            },
                            false,
                        );
                        cx.notify();
                    }))
                    .child(if self.broad_scores {
                        "All Scores"
                    } else {
                        "Smart"
                    }),
            )
            .child(
                div()
                    .id("ws-btn-mode")
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(c(BG_ELEVATED))
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(TEXT_PRIMARY))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.mode = next_mode(this.mode);
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child(match self.mode {
                        SearchMode::Hybrid => "Hybrid",
                        SearchMode::Vector => "Vector",
                        SearchMode::Keyword => "Keyword",
                    }),
            );

        let search_header = div()
            .w_full()
            .px(px(20.0))
            .pt(px(4.0))
            .pb(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(input_well)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_x(px(10.0))
                    .gap_y(px(6.0))
                    .child(kind_tabs)
                    .child(controls),
            );

        // 2. Results list (clean rounded pills, basename-first hierarchy)
        let results_pane: AnyElement = if self.hits.is_empty() {
            let msg = if self.query.is_empty() && self.media.is_none() {
                "Type to filter offline instantly.\nPress Enter for Gemini multimodal semantic search."
            } else if self.searching {
                "Searching Gemini embedding space…"
            } else if self.mode == SearchMode::Keyword {
                "No keyword matches."
            } else {
                "No instant keyword matches.\nPress Enter for Gemini semantic search."
            };
            div()
                .w(px(360.0))
                .h_full()
                .flex_shrink_0()
                .p(px(20.0))
                .text_size(px(13.0))
                .text_color(c(TEXT_MUTED))
                .child(msg)
                .into_any_element()
        } else {
            let mut list = div()
                .id("ws-results-scroll")
                .w(px(360.0))
                .h_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .p(px(10.0))
                .gap(px(3.0))
                .overflow_y_scroll()
                .track_scroll(&self.results_scroll);

            for (idx, hit) in self.hits.iter().enumerate() {
                let sel = idx == self.selected;
                let (name, parent_dir) = split_rel_path(&hit.rel_path);
                let mut parts = Vec::new();
                if !parent_dir.is_empty() {
                    parts.push(parent_dir);
                }
                parts.push(hit.locator.clone());
                parts.push(score_label(hit));
                if hit.matching_chunks > 1 {
                    parts.push(format!("{} chunks", hit.matching_chunks));
                }
                let meta = parts.join(" · ");

                list = list.child(
                    div()
                        .id(("ws-row", idx))
                        .w_full()
                        .px(px(12.0))
                        .py(px(9.0))
                        .rounded(px(8.0))
                        .bg(if sel { c(BG_SELECTED) } else { c(BG_WINDOW) })
                        .hover(move |s| {
                            if sel {
                                s.bg(c(BG_SELECTED))
                            } else {
                                s.bg(c(BG_HOVER))
                            }
                        })
                        .cursor_pointer()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let now = Instant::now();
                            let is_double = this.last_row_click.is_some_and(|(prev, at)| {
                                prev == idx
                                    && at.elapsed() <= Duration::from_millis(DOUBLE_CLICK_MS)
                            });
                            this.selected = idx;
                            this.last_row_click = Some((idx, now));
                            this.refresh_preview(cx);
                            if is_double {
                                this.last_row_click = None;
                                if let Some(h) = this.selected_hit() {
                                    match open_existing_path(Path::new(&h.path)) {
                                        Ok(()) => this.set_banner("Opened file", false),
                                        Err(msg) => this.set_banner(msg, true),
                                    }
                                }
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(kind_dot(hit.kind.as_str()))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .text_size(px(13.5))
                                        .font_weight(if sel {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(c(TEXT_PRIMARY))
                                        .child(name),
                                ),
                        )
                        .child(
                            div()
                                .pl(px(15.0))
                                .truncate()
                                .text_size(px(11.5))
                                .text_color(if sel {
                                    c(TEXT_SECONDARY)
                                } else {
                                    c(TEXT_MUTED)
                                })
                                .child(meta),
                        ),
                );
            }
            list.into_any_element()
        };

        // 3. Spacious live preview pane
        let preview_pane: AnyElement = match self.selected_hit() {
            None => div()
                .flex_1()
                .h_full()
                .p(px(28.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(TEXT_SECONDARY))
                        .child("Live Preview"),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(c(TEXT_MUTED))
                        .child(
                            "Select a search result to inspect code, highlighted excerpts, PDF pages, images, or video frames.",
                        ),
                )
                .into_any_element(),
            Some(hit) => {
                let (name, _) = split_rel_path(&hit.rel_path);
                let mut pane = div()
                    .id("ws-preview-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .p(px(22.0))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .overflow_y_scroll();

                pane = pane
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(17.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT_PRIMARY))
                                    .child(name),
                            )
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_size(px(12.0))
                                    .text_color(c(TEXT_MUTED))
                                    .truncate()
                                    .child(hit.path.clone()),
                            )
                            .child(
                                div()
                                    .pt(px(6.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(kind_badge(hit.kind.as_str()))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(c(TEXT_SECONDARY))
                                            .child(match &self.preview_file_size {
                                                Some(sz) => format!(
                                                    "{} · {} · {sz}",
                                                    hit.locator,
                                                    score_label(hit)
                                                ),
                                                None => format!(
                                                    "{} · {}",
                                                    hit.locator,
                                                    score_label(hit)
                                                ),
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("ws-open-file")
                                    .px(px(14.0))
                                    .py(px(6.0))
                                    .rounded(px(7.0))
                                    .bg(c(ACCENT))
                                    .hover(|s| s.bg(c(ACCENT_HOVER)))
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT_PRIMARY))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(h) = this.selected_hit() {
                                            match open_existing_path(Path::new(&h.path)) {
                                                Ok(()) => this.set_banner("Opened file", false),
                                                Err(msg) => this.set_banner(msg, true),
                                            }
                                            cx.notify();
                                        }
                                    }))
                                    .child("Open File"),
                            )
                            .child(
                                div()
                                    .id("ws-open-folder")
                                    .px(px(13.0))
                                    .py(px(6.0))
                                    .rounded(px(7.0))
                                    .bg(c(BG_CARD))
                                    .hover(|s| s.bg(c(BG_HOVER)))
                                    .text_size(px(12.5))
                                    .text_color(c(TEXT_SECONDARY))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(h) = this.selected_hit() {
                                            match open_existing_parent_folder(Path::new(&h.path)) {
                                                Ok(()) => this.set_banner("Opened folder", false),
                                                Err(msg) => this.set_banner(msg, true),
                                            }
                                            cx.notify();
                                        }
                                    }))
                                    .child("Open Folder"),
                            )
                            .child(
                                div()
                                    .id("ws-copy-path")
                                    .px(px(13.0))
                                    .py(px(6.0))
                                    .rounded(px(7.0))
                                    .bg(c(BG_CARD))
                                    .hover(|s| s.bg(c(BG_HOVER)))
                                    .text_size(px(12.5))
                                    .text_color(c(TEXT_SECONDARY))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(h) = this.selected_hit() {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                h.path.clone(),
                                            ));
                                            this.set_banner("Copied full path", false);
                                            cx.notify();
                                        }
                                    }))
                                    .child("Copy Path"),
                            ),
                    );

                if let Some(thumb) = &self.thumb_path {
                    pane = pane.child(
                        div()
                            .w_full()
                            .h(px(300.0))
                            .p(px(10.0))
                            .rounded(px(10.0))
                            .bg(c(BG_INPUT))
                            .border_1()
                            .border_color(c(BORDER))
                            .flex()
                            .items_center()
                            .justify_center()
                            .overflow_hidden()
                            .child(
                                img(thumb.clone())
                                    .object_fit(ObjectFit::Contain)
                                    .max_w_full()
                                    .max_h(px(280.0)),
                            ),
                    );
                }

                if !self.preview_text.trim().is_empty() {
                    pane = pane.child(
                        div()
                            .w_full()
                            .p(px(16.0))
                            .rounded(px(10.0))
                            .bg(c(BG_INPUT))
                            .border_1()
                            .border_color(c(BORDER))
                            .font_family(FONT_MONO)
                            .text_size(px(12.5))
                            .text_color(c(TEXT_SECONDARY))
                            .child(self.preview_text.clone()),
                    );
                }

                pane.into_any_element()
            }
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(search_header)
            .child(hairline_h())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(results_pane)
                    .child(hairline_v())
                    .child(preview_pane),
            )
            .into_any_element()
    }
}
