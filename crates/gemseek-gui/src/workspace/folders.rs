use gemseek::desktop::format_bytes;
use gemseek::types::FileKind;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use super::WorkspaceView;
use crate::state::format_eta_long;
use crate::theme::{
    ACCENT, ACCENT_HOVER, ACCENT_TEXT, BG_CARD, BG_ELEVATED, BG_HOVER, BORDER, CLOSE_HOVER,
    FONT_MONO, STATUS_OK, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, c, hairline_h, kind_badge,
    kind_color, progress_bar, section_heading,
};

impl WorkspaceView {
    pub(super) fn render_folders_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut inner = div()
            .w_full()
            .max_w(px(860.0))
            .flex_shrink_0()
            .pb(px(16.0))
            .flex()
            .flex_col()
            .gap(px(22.0));

        // Top actions row
        inner =
            inner.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT_PRIMARY))
                                    .child("Folders & Index"),
                            )
                            .child(div().text_size(px(13.0)).text_color(c(TEXT_MUTED)).child(
                                "Watched folders, indexing completion ETA, and indexed files.",
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("btn-add-folder")
                                    .px(px(14.0))
                                    .py(px(7.0))
                                    .rounded(px(8.0))
                                    .bg(c(ACCENT))
                                    .hover(|s| s.bg(c(ACCENT_HOVER)))
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT_PRIMARY))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_watch_folder(cx);
                                    }))
                                    .child("+ Add Folder"),
                            )
                            .child(
                                div()
                                    .id("btn-rescan")
                                    .px(px(14.0))
                                    .py(px(7.0))
                                    .rounded(px(8.0))
                                    .bg(c(BG_CARD))
                                    .hover(|s| s.bg(c(BG_HOVER)))
                                    .text_size(px(13.0))
                                    .text_color(c(TEXT_SECONDARY))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_daemon_rescan(cx);
                                    }))
                                    .child("Rescan"),
                            ),
                    ),
            );

        let Some(snap) = &self.snapshot else {
            return div()
                .id("ws-folders-scroll")
                .size_full()
                .p(px(28.0))
                .overflow_y_scroll()
                .child(inner.child(div().text_color(c(TEXT_MUTED)).child("Loading index…")))
                .into_any_element();
        };

        // Overall progress & ETA card
        if !snap.daemon.watch_roots.is_empty() {
            let p = &snap.progress;
            let scanning = p.limited_by.is_empty();
            let done = !scanning && p.remaining_chunks == 0;
            let bar_col = if scanning {
                TEXT_MUTED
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
                format!(
                    "Est. ~{} remaining ({})",
                    format_eta_long(p.eta_secs),
                    p.limited_by
                )
            };
            let total_chunks = p.completed_chunks.saturating_add(p.remaining_chunks);
            let files_line = if scanning {
                "Scanning watched folders…".to_string()
            } else {
                format!(
                    "{:.1}% · {} / {} files indexed",
                    p.percent, p.indexed_files, p.total_files
                )
            };
            let chunks_line = if scanning {
                String::new()
            } else {
                format!(
                    "{} / {} chunks ({} left)",
                    p.completed_chunks, total_chunks, p.remaining_chunks
                )
            };

            inner = inner.child(
                div()
                    .w_full()
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(c(BG_CARD))
                    .border_1()
                    .border_color(c(BORDER))
                    .flex()
                    .flex_col()
                    .gap(px(11.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(section_heading("Overall Indexing Progress"))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(if done { STATUS_OK } else { ACCENT_TEXT }))
                                    .child(eta_text),
                            ),
                    )
                    .child(progress_bar(p.percent / 100.0, bar_col))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(12.5))
                            .child(div().text_color(c(TEXT_SECONDARY)).child(files_line))
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_size(px(12.0))
                                    .text_color(c(TEXT_MUTED))
                                    .child(chunks_line),
                            ),
                    ),
            );
        }

        // Watched folders boxed list
        let mut watch_group = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(section_heading("Watched Folders"));

        if snap.daemon.watch_roots.is_empty() {
            watch_group = watch_group.child(
                div()
                    .p(px(18.0))
                    .rounded(px(12.0))
                    .bg(c(BG_CARD))
                    .border_1()
                    .border_color(c(BORDER))
                    .text_size(px(13.0))
                    .text_color(c(TEXT_MUTED))
                    .child(
                        "No watched folders yet. Click + Add Folder to start background indexing.",
                    ),
            );
        } else {
            let mut list_box = div()
                .w_full()
                .rounded(px(12.0))
                .bg(c(BG_CARD))
                .border_1()
                .border_color(c(BORDER))
                .overflow_hidden()
                .flex()
                .flex_col();

            for (idx, root) in snap.daemon.watch_roots.iter().enumerate() {
                if idx > 0 {
                    list_box = list_box.child(hairline_h());
                }
                let path_for_remove = root.path.clone();
                let root_prog = snap.progress.roots.iter().find(|p| p.path == root.path);
                let mut row = div()
                    .w_full()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(9.0))
                    .child(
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
                                    .gap(px(2.0))
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .font_family(FONT_MONO)
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c(TEXT_PRIMARY))
                                            .truncate()
                                            .child(root.path.clone()),
                                    )
                                    .child(
                                        div().text_size(px(11.5)).text_color(c(TEXT_MUTED)).child(
                                            format!(
                                                "PDF {}p · Audio {}s · Video {}s · Prune {}",
                                                root.pdf_pages,
                                                root.audio_secs,
                                                root.video_secs,
                                                if root.prune { "on" } else { "off" }
                                            ),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("btn-rm-folder", idx))
                                    .px(px(11.0))
                                    .py(px(5.0))
                                    .rounded(px(7.0))
                                    .bg(c(BG_ELEVATED))
                                    .hover(|s| s.bg(c(CLOSE_HOVER)).text_color(c(TEXT_PRIMARY)))
                                    .text_size(px(12.0))
                                    .text_color(c(TEXT_SECONDARY))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_folder(path_for_remove.clone(), cx);
                                    }))
                                    .child("Remove"),
                            ),
                    );

                if let Some(rp) = root_prog {
                    let done = rp.remaining_chunks == 0;
                    let col = if done { STATUS_OK } else { ACCENT };
                    let eta_lbl = if done {
                        "Up to date".to_string()
                    } else {
                        format!(
                            "~{} left · {} chunks remaining",
                            format_eta_long(rp.eta_secs),
                            rp.remaining_chunks
                        )
                    };
                    row = row.child(progress_bar(rp.percent / 100.0, col)).child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(12.0))
                            .child(div().text_color(c(TEXT_SECONDARY)).child(format!(
                                "{:.1}% · {}/{} files",
                                rp.percent, rp.indexed_files, rp.total_files
                            )))
                            .child(
                                div()
                                    .text_color(c(if done { STATUS_OK } else { ACCENT_TEXT }))
                                    .child(eta_lbl),
                            ),
                    );
                }

                list_box = list_box.child(row);
            }
            watch_group = watch_group.child(list_box);
        }
        inner = inner.child(watch_group);

        // Indexed modalities card
        let max_chunks = snap
            .status
            .chunks_by_kind
            .values()
            .copied()
            .max()
            .unwrap_or(1)
            .max(1) as f32;
        let mut table = div()
            .w_full()
            .rounded(px(12.0))
            .bg(c(BG_CARD))
            .border_1()
            .border_color(c(BORDER))
            .overflow_hidden()
            .flex()
            .flex_col();

        for (i, kind) in FileKind::ALL.into_iter().enumerate() {
            let f_cnt = snap.status.files_by_kind.get(&kind).copied().unwrap_or(0);
            let c_cnt = snap.status.chunks_by_kind.get(&kind).copied().unwrap_or(0);
            let ratio = if c_cnt == 0 {
                0.0
            } else {
                (c_cnt as f32 / max_chunks).clamp(0.03, 1.0)
            };
            let f_lbl = if f_cnt == 1 { "file" } else { "files" };
            let c_lbl = if c_cnt == 1 { "chunk" } else { "chunks" };
            if i > 0 {
                table = table.child(hairline_h());
            }
            table = table.child(
                div()
                    .w_full()
                    .px(px(16.0))
                    .py(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(18.0))
                    .child(
                        div()
                            .w(px(120.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(kind_badge(kind.as_str())),
                    )
                    .child(div().flex_1().child(progress_bar(
                        ratio,
                        if f_cnt > 0 {
                            kind_color(kind.as_str())
                        } else {
                            BORDER
                        },
                    )))
                    .child(
                        div()
                            .w(px(170.0))
                            .flex_shrink_0()
                            .font_family(FONT_MONO)
                            .text_size(px(12.0))
                            .text_color(if f_cnt > 0 {
                                c(TEXT_SECONDARY)
                            } else {
                                c(TEXT_MUTED)
                            })
                            .child(format!("{f_cnt} {f_lbl} · {c_cnt} {c_lbl}")),
                    ),
            );
        }

        inner = inner
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(section_heading("Indexed Corpus"))
                    .child(table),
            )
            .child(
                div()
                    .font_family(FONT_MONO)
                    .text_size(px(11.5))
                    .text_color(c(TEXT_MUTED))
                    .child(format!(
                        "{} ({}) · {} ({}d) · {} pending cache",
                        snap.status.db_path,
                        format_bytes(snap.status.db_size_bytes),
                        snap.status.model,
                        snap.status.dimensions,
                        snap.status.pending_cached_chunks
                    )),
            );

        div()
            .id("ws-folders-scroll")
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
