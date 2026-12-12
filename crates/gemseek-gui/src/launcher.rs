//! Raycast / GNOME Spotlight-style floating quick launcher (`gemseek-gui --launcher`).
//! Native Adwaita Dark cool-charcoal palette with `Adwaita Sans` / `Adwaita Mono` typography.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gemseek::config::resolve_api_key;
use gemseek::db::Db;
use gemseek::desktop::{
    format_bytes, kind_filter_label, mode_label, next_kind_filter, next_mode, score_label,
};
use gemseek::gemini::GeminiClient;
use gemseek::search::{SearchOptions, run_search, search_with_vector};
use gemseek::types::{FileKind, SearchHit, SearchMode};
use gpui::{
    AnyElement, AsyncApp, ClipboardItem, Context, FocusHandle, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ObjectFit, ParentElement, PathPromptOptions, Render,
    ScrollHandle, StatefulInteractiveElement, Styled, StyledImage, WeakEntity, Window, div, img,
    px,
};

use crate::state::{
    AppSnapshot, MediaAttachment, ensure_visual_thumbnail, launch_full_app, load_snapshot_light,
    open_existing_parent_folder, open_existing_path, preview_text_for_hit,
};
use crate::text_input::{InputEdit, TextBuffer};
use crate::theme::{
    ACCENT, ACCENT_HOVER, ACCENT_TEXT, ACCENT_TINT, BG_CARD, BG_ELEVATED, BG_HOVER, BG_INPUT,
    BG_SELECTED, BG_SIDEBAR, BG_WINDOW, BORDER, BORDER_STRONG, FONT_MONO, FONT_UI, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY, c, daemon_status_color, hairline_h, hairline_v, key_hint,
    kind_badge, kind_dot, split_rel_path, status_dot,
};

const LAUNCHER_LIMIT: usize = 30;
const DOUBLE_CLICK_MS: u64 = 450;

pub struct LauncherView {
    db_path: PathBuf,
    config_path: PathBuf,
    req_model: Option<String>,
    req_dim: Option<usize>,
    rt: Arc<tokio::runtime::Runtime>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    query: TextBuffer,
    mode: SearchMode,
    kind: Option<FileKind>,
    broad_scores: bool,
    media: Option<MediaAttachment>,
    hits: Vec<SearchHit>,
    selected: usize,
    preview_text: String,
    preview_file_size: Option<String>,
    preview_for: Option<(String, Option<usize>)>,
    thumb_path: Option<PathBuf>,
    thumb_seq: u64,
    searching: bool,
    search_seq: u64,
    semantic_key: Option<String>,
    notice: Option<String>,
    snapshot: Option<AppSnapshot>,
    last_row_click: Option<(usize, Instant)>,
}

impl LauncherView {
    pub fn new(
        db_path: PathBuf,
        config_path: PathBuf,
        req_model: Option<String>,
        req_dim: Option<usize>,
        rt: Arc<tokio::runtime::Runtime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let snapshot =
            load_snapshot_light(&db_path, &config_path, req_model.as_deref(), req_dim).ok();

        Self {
            db_path,
            config_path,
            req_model,
            req_dim,
            rt,
            focus_handle,
            scroll_handle: ScrollHandle::new(),
            query: TextBuffer::default(),
            mode: SearchMode::Hybrid,
            kind: None,
            broad_scores: false,
            media: None,
            hits: Vec::new(),
            selected: 0,
            preview_text: String::new(),
            preview_file_size: None,
            preview_for: None,
            thumb_path: None,
            thumb_seq: 0,
            searching: false,
            search_seq: 0,
            semantic_key: None,
            notice: None,
            snapshot,
            last_row_click: None,
        }
    }

    fn current_semantic_key(&self) -> String {
        let media_s = self
            .media
            .as_ref()
            .map(|m| m.path().to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{media_s}",
            self.query.as_str().trim(),
            self.mode,
            kind_filter_label(self.kind),
            self.broad_scores
        )
    }

    fn selected_hit(&self) -> Option<&SearchHit> {
        self.hits.get(self.selected)
    }

    fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        let want = self
            .selected_hit()
            .map(|h| (h.path.clone(), h.line_start));
        if want == self.preview_for {
            return;
        }
        self.preview_text = self
            .selected_hit()
            .map(preview_text_for_hit)
            .unwrap_or_default();
        self.preview_file_size = self
            .selected_hit()
            .and_then(|h| std::fs::metadata(&h.path).ok())
            .map(|m| format_bytes(m.len()));
        self.preview_for = want;

        self.thumb_seq = self.thumb_seq.wrapping_add(1);
        let seq = self.thumb_seq;
        let Some(hit) = self.selected_hit().cloned() else {
            self.thumb_path = None;
            return;
        };
        if is_previewable_image(&hit) {
            self.thumb_path = Some(PathBuf::from(&hit.path));
            return;
        }
        self.thumb_path = None;
        if matches!(hit.kind, FileKind::Pdf | FileKind::Video) {
            cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let res = cx
                    .background_executor()
                    .spawn(async move { ensure_visual_thumbnail(&hit) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.thumb_seq == seq {
                        this.thumb_path = res;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            self.selected = 0;
            return;
        }
        let max = (self.hits.len() - 1) as isize;
        let next = (self.selected as isize + delta).clamp(0, max) as usize;
        if next != self.selected {
            self.selected = next;
            self.scroll_handle.scroll_to_item(self.selected);
            self.refresh_preview(cx);
            cx.notify();
        }
    }

    fn build_search_options(&self, mode: SearchMode) -> SearchOptions {
        let mut image_path = None;
        let mut audio_path = None;
        let mut video_path = None;
        if let Some(m) = &self.media {
            match m {
                MediaAttachment::Image(p) => image_path = Some(p.clone()),
                MediaAttachment::Audio(p) => audio_path = Some(p.clone()),
                MediaAttachment::Video(p) => video_path = Some(p.clone()),
            }
        }
        let q = self.query.as_str().trim();
        SearchOptions {
            query: (!q.is_empty()).then(|| q.to_string()),
            image_path,
            audio_path,
            video_path,
            mode,
            kinds: self.kind.into_iter().collect(),
            path_prefix: None,
            exts: Vec::new(),
            limit: LAUNCHER_LIMIT,
            chunks: false,
            min_score: if self.broad_scores { Some(0.0) } else { None },
        }
    }

    fn trigger_local_search(&mut self, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        self.searching = false;
        self.notice = None;

        let q = self.query.as_str().trim().to_string();
        if q.is_empty() {
            self.hits.clear();
            self.selected = 0;
            self.refresh_preview(cx);
            cx.notify();
            return;
        }

        let db_path = self.db_path.clone();
        let req_model = self.req_model.clone();
        let req_dim = self.req_dim;
        let opts = SearchOptions {
            query: Some(q.clone()),
            image_path: None,
            audio_path: None,
            video_path: None,
            mode: SearchMode::Keyword,
            kinds: self.kind.into_iter().collect(),
            path_prefix: None,
            exts: Vec::new(),
            limit: LAUNCHER_LIMIT,
            chunks: false,
            min_score: None,
        };

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let db = Db::open_existing(&db_path, req_model.as_deref(), req_dim)
                        .map_err(|e| e.to_string())?;
                    search_with_vector(&db, None, Some(&q), SearchMode::Keyword, &opts)
                        .map_err(|e| e.to_string())
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.search_seq != seq {
                    return;
                }
                match res {
                    Ok(hits) => {
                        this.hits = hits;
                        this.selected = 0;
                        this.refresh_preview(cx);
                    }
                    Err(e) => {
                        this.notice = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn trigger_semantic_search(&mut self, cx: &mut Context<Self>) {
        if self.query.as_str().trim().is_empty() && self.media.is_none() {
            return;
        }
        let eff_mode = if self.media.is_some() && self.mode == SearchMode::Keyword {
            SearchMode::Vector
        } else {
            self.mode
        };
        if eff_mode == SearchMode::Keyword {
            self.trigger_local_search(cx);
            return;
        }

        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let key = self.current_semantic_key();
        self.searching = true;
        self.notice = None;
        cx.notify();

        let db_path = self.db_path.clone();
        let config_path = self.config_path.clone();
        let req_model = self.req_model.clone();
        let req_dim = self.req_dim;
        let opts = self.build_search_options(eff_mode);
        let rt = self.rt.clone();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let db = Db::open_existing(&db_path, req_model.as_deref(), req_dim)
                        .map_err(|e| e.to_string())?;
                    let (maybe_key, _) = resolve_api_key(None, &config_path);
                    let api_key = maybe_key.ok_or_else(|| {
                        "No API key configured. Press Ctrl+, to open Settings.".to_string()
                    })?;
                    let client = GeminiClient::new(api_key, db.model().to_string(), db.dimensions())
                        .map_err(|e| e.to_string())?;
                    rt.block_on(run_search(&db, Some(&client), &opts))
                        .map_err(|e| e.to_string())
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.search_seq != seq {
                    return;
                }
                this.searching = false;
                match res {
                    Ok(hits) => {
                        this.hits = hits;
                        this.selected = 0;
                        this.semantic_key = Some(key);
                        if this.hits.is_empty() {
                            this.notice = Some(
                                "No semantic matches above noise threshold (Ctrl+B for all)."
                                    .into(),
                            );
                        }
                        this.refresh_preview(cx);
                    }
                    Err(e) => {
                        this.notice = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_media_attachment(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Attach image, audio, or video for cross-modal search".into()),
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            if let Ok(Ok(Some(mut paths))) = rx.await
                && let Some(path) = paths.pop()
            {
                let _ = this.update(cx, |this, cx| {
                    match MediaAttachment::from_path(path) {
                        Ok(att) => {
                            this.media = Some(att);
                            this.semantic_key = None;
                            this.notice = Some("Media attached — press Enter to search.".into());
                        }
                        Err(e) => this.notice = Some(e),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_selected_and_quit(&mut self, cx: &mut Context<Self>) {
        if let Some(hit) = self.selected_hit() {
            match open_existing_path(Path::new(&hit.path)) {
                Ok(()) => cx.quit(),
                Err(msg) => {
                    self.notice = Some(msg.into());
                    cx.notify();
                }
            }
        }
    }

    fn open_selected_folder_and_quit(&mut self, cx: &mut Context<Self>) {
        if let Some(hit) = self.selected_hit() {
            match open_existing_parent_folder(Path::new(&hit.path)) {
                Ok(()) => cx.quit(),
                Err(msg) => {
                    self.notice = Some(msg.into());
                    cx.notify();
                }
            }
        }
    }

    fn copy_selected_path(&mut self, cx: &mut Context<Self>) {
        if let Some(hit) = self.selected_hit() {
            cx.write_to_clipboard(ClipboardItem::new_string(hit.path.clone()));
            self.notice = Some("Copied full path".into());
            cx.notify();
        }
    }

    fn open_full_app_and_quit(&mut self, cx: &mut Context<Self>) {
        launch_full_app(&self.db_path, self.req_model.as_deref(), self.req_dim);
        cx.quit();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let shift = ks.modifiers.shift;

        match ks.key.as_str() {
            "escape" => {
                if !self.query.is_empty() || self.media.is_some() {
                    self.query.clear();
                    self.media = None;
                    self.semantic_key = None;
                    self.trigger_local_search(cx);
                } else {
                    cx.quit();
                }
                return;
            }
            "up" => {
                self.move_selection(-1, cx);
                return;
            }
            "down" => {
                self.move_selection(1, cx);
                return;
            }
            "tab" => {
                self.kind = next_kind_filter(self.kind, !shift);
                self.semantic_key = None;
                self.trigger_local_search(cx);
                return;
            }
            "enter" => {
                let needs_semantic = (self.mode != SearchMode::Keyword || self.media.is_some())
                    && (!self.query.as_str().trim().is_empty() || self.media.is_some())
                    && self.semantic_key.as_deref() != Some(self.current_semantic_key().as_str());
                if needs_semantic {
                    self.trigger_semantic_search(cx);
                } else if !self.hits.is_empty() {
                    self.open_selected_and_quit(cx);
                }
                return;
            }
            _ => {}
        }

        if ctrl {
            match ks.key.as_str() {
                "m" | "t" => {
                    self.mode = next_mode(self.mode);
                    self.semantic_key = None;
                    self.trigger_local_search(cx);
                    return;
                }
                "b" => {
                    self.broad_scores = !self.broad_scores;
                    self.semantic_key = None;
                    self.notice = Some(if self.broad_scores {
                        "Score filter: All Scores (min-score 0)".into()
                    } else {
                        "Score filter: Smart".into()
                    });
                    cx.notify();
                    return;
                }
                "f" => {
                    self.pick_media_attachment(cx);
                    return;
                }
                "o" => {
                    self.open_selected_folder_and_quit(cx);
                    return;
                }
                "y" => {
                    self.copy_selected_path(cx);
                    return;
                }
                "," => {
                    self.open_full_app_and_quit(cx);
                    return;
                }
                "n" => {
                    self.move_selection(1, cx);
                    return;
                }
                "p" => {
                    self.move_selection(-1, cx);
                    return;
                }
                _ => {}
            }
        }

        let clip = cx.read_from_clipboard().and_then(|c| c.text());
        match self.query.handle_key_down(ev, clip.as_deref()) {
            InputEdit::Changed => {
                self.semantic_key = None;
                self.trigger_local_search(cx);
            }
            InputEdit::CursorMoved => cx.notify(),
            InputEdit::None => {}
        }
    }

    fn render_search_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mode_str = mode_label(self.mode);
        let kind_str = kind_filter_label(self.kind);

        let mut bar = div()
            .w_full()
            .h(px(60.0))
            .px(px(18.0))
            .bg(c(BG_SIDEBAR))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.start_window_move();
            })
            .child(
                div()
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded(px(6.0))
                    .bg(c(ACCENT))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .line_height(gpui::relative(1.0))
                    .text_color(c(TEXT_PRIMARY))
                    .flex_shrink_0()
                    .child("◆"),
            )
            .child(self.query.render_inline(
                "Search files, code, lyrics, quotes…",
                true,
                16.5,
            ));

        if let Some(att) = &self.media {
            bar = bar.child(
                div()
                    .id("clear-media-chip")
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(c(ACCENT_TINT))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(ACCENT_TEXT))
                    .cursor_pointer()
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.media = None;
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child(format!("{} ×", att.short_label())),
            );
        }

        if self.searching {
            bar = bar.child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(ACCENT_TEXT))
                    .flex_shrink_0()
                    .child("Searching…"),
            );
        } else if !self.query.is_empty() || self.media.is_some() {
            bar = bar.child(
                div()
                    .id("launcher-search-btn")
                    .px(px(12.0))
                    .py(px(5.0))
                    .rounded(px(7.0))
                    .bg(c(ACCENT))
                    .hover(|s| s.bg(c(ACCENT_HOVER)))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(TEXT_PRIMARY))
                    .cursor_pointer()
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.trigger_semantic_search(cx);
                    }))
                    .child("Search"),
            );
        }

        bar = bar
            .child(
                div()
                    .id("launcher-mode-pill")
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(c(BG_ELEVATED))
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(TEXT_SECONDARY))
                    .cursor_pointer()
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.mode = next_mode(this.mode);
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child(mode_str),
            )
            .child(
                div()
                    .id("launcher-kind-pill")
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(if self.kind.is_some() {
                        c(ACCENT_TINT)
                    } else {
                        c(BG_ELEVATED)
                    })
                    .hover(|s| s.bg(if self.kind.is_some() { c(ACCENT_TINT) } else { c(BG_HOVER) }))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if self.kind.is_some() {
                        c(ACCENT_TEXT)
                    } else {
                        c(TEXT_SECONDARY)
                    })
                    .cursor_pointer()
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.kind = next_kind_filter(this.kind, true);
                        this.semantic_key = None;
                        this.trigger_local_search(cx);
                    }))
                    .child(kind_str),
            );

        bar.into_any_element()
    }

    fn render_results_list(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.hits.is_empty() {
            let empty_msg = if let Some(note) = &self.notice {
                note.clone()
            } else if self.query.is_empty() && self.media.is_none() {
                "Type to filter offline instantly.\nPress Enter for Gemini semantic search."
                    .to_string()
            } else if self.searching {
                "Running semantic search…".to_string()
            } else if self.mode == SearchMode::Keyword {
                "No keyword matches.".to_string()
            } else {
                "No instant keyword matches.\nPress Enter for Gemini semantic search.".to_string()
            };
            return div()
                .w(px(340.0))
                .h_full()
                .p(px(20.0))
                .flex_shrink_0()
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(c(TEXT_MUTED))
                        .child(empty_msg),
                )
                .into_any_element();
        }

        let mut list = div()
            .id("launcher-results-scroll")
            .w(px(340.0))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .p(px(10.0))
            .gap(px(3.0))
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle);

        for (idx, hit) in self.hits.iter().enumerate() {
            let is_sel = idx == self.selected;
            let (name, parent_dir) = split_rel_path(&hit.rel_path);
            let mut meta_parts = Vec::new();
            if !parent_dir.is_empty() {
                meta_parts.push(parent_dir);
            }
            meta_parts.push(hit.locator.clone());
            meta_parts.push(score_label(hit));
            let meta = meta_parts.join(" · ");

            list = list.child(
                div()
                    .id(("launcher-row", idx))
                    .w_full()
                    .px(px(12.0))
                    .py(px(9.0))
                    .rounded(px(8.0))
                    .bg(if is_sel { c(BG_SELECTED) } else { c(BG_WINDOW) })
                    .hover(move |s| {
                        if is_sel {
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
                            prev == idx && at.elapsed() <= Duration::from_millis(DOUBLE_CLICK_MS)
                        });
                        this.selected = idx;
                        this.last_row_click = Some((idx, now));
                        this.refresh_preview(cx);
                        if is_double {
                            this.last_row_click = None;
                            this.open_selected_and_quit(cx);
                        } else {
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .w_full()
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
                                    .font_weight(if is_sel {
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
                            .text_color(if is_sel {
                                c(TEXT_SECONDARY)
                            } else {
                                c(TEXT_MUTED)
                            })
                            .child(meta),
                    ),
            );
        }

        list.into_any_element()
    }

    fn render_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(hit) = self.selected_hit() else {
            return div()
                .flex_1()
                .h_full()
                .p(px(22.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(14.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(TEXT_PRIMARY))
                        .child("Gemseek Quick Search"),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(c(TEXT_MUTED))
                        .child(
                            "Offline keyword search runs locally with zero API calls. Press Enter for Gemini multimodal search across PDFs, images, audio, video, docs, and code.",
                        ),
                )
                .into_any_element();
        };

        let (name, _) = split_rel_path(&hit.rel_path);
        let mut pane = div()
            .id("launcher-preview-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .p(px(18.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .overflow_y_scroll();

        pane = pane
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(TEXT_PRIMARY))
                            .child(name),
                    )
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(11.5))
                            .text_color(c(TEXT_MUTED))
                            .truncate()
                            .child(hit.path.clone()),
                    )
                    .child(
                        div()
                            .pt(px(4.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(kind_badge(hit.kind.as_str()))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(c(TEXT_SECONDARY))
                                    .child(match &self.preview_file_size {
                                        Some(sz) => {
                                            format!("{} · {} · {sz}", hit.locator, score_label(hit))
                                        }
                                        None => format!("{} · {}", hit.locator, score_label(hit)),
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
                            .id("launcher-btn-open")
                            .px(px(12.0))
                            .py(px(5.0))
                            .rounded(px(7.0))
                            .bg(c(ACCENT))
                            .hover(|s| s.bg(c(ACCENT_HOVER)))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(TEXT_PRIMARY))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_selected_and_quit(cx);
                            }))
                            .child("Open"),
                    )
                    .child(
                        div()
                            .id("launcher-btn-folder")
                            .px(px(11.0))
                            .py(px(5.0))
                            .rounded(px(7.0))
                            .bg(c(BG_CARD))
                            .hover(|s| s.bg(c(BG_HOVER)))
                            .text_size(px(12.0))
                            .text_color(c(TEXT_SECONDARY))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_selected_folder_and_quit(cx);
                            }))
                            .child("Folder"),
                    )
                    .child(
                        div()
                            .id("launcher-btn-copy")
                            .px(px(11.0))
                            .py(px(5.0))
                            .rounded(px(7.0))
                            .bg(c(BG_CARD))
                            .hover(|s| s.bg(c(BG_HOVER)))
                            .text_size(px(12.0))
                            .text_color(c(TEXT_SECONDARY))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy_selected_path(cx);
                            }))
                            .child("Copy Path"),
                    ),
            );

        if let Some(thumb) = &self.thumb_path {
            pane = pane.child(
                div()
                    .w_full()
                    .h(px(210.0))
                    .p(px(8.0))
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
                            .max_h(px(194.0)),
                    ),
            );
        }

        if !self.preview_text.trim().is_empty() {
            pane = pane.child(
                div()
                    .w_full()
                    .p(px(14.0))
                    .rounded(px(10.0))
                    .bg(c(BG_INPUT))
                    .border_1()
                    .border_color(c(BORDER))
                    .font_family(FONT_MONO)
                    .text_size(px(12.0))
                    .text_color(c(TEXT_SECONDARY))
                    .child(self.preview_text.clone()),
            );
        }

        pane.into_any_element()
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let (dot_color, status_text) = match &self.snapshot {
            Some(snap) => {
                let col = daemon_status_color(snap.daemon.running, &snap.daemon.state);
                let files: usize = snap.status.files_by_kind.values().sum();
                let files_lbl = if files == 1 { "file" } else { "files" };
                let st = if snap.daemon.running {
                    snap.daemon.state.as_str()
                } else {
                    "stopped"
                };
                (
                    col,
                    format!(
                        "{st} · {}/{} RPD · {files} {files_lbl}",
                        snap.daemon.daily_calls_count, snap.daemon.rpd_limit
                    ),
                )
            }
            None => (TEXT_MUTED, "No index yet".to_string()),
        };

        div()
            .w_full()
            .h(px(38.0))
            .px(px(16.0))
            .bg(c(BG_SIDEBAR))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(14.0))
                    .child(key_hint("↵", "Search / Open"))
                    .child(key_hint("Tab", "Kind"))
                    .child(key_hint("^T", "Mode"))
                    .child(key_hint("^F", "Media"))
                    .child(key_hint("^,", "Full App")),
            )
            .child(
                div()
                    .id("launcher-open-full")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .hover(|s| s.bg(c(BG_HOVER)))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_full_app_and_quit(cx);
                    }))
                    .child(status_dot(dot_color))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(if self.notice.is_some() {
                                c(ACCENT_TEXT)
                            } else {
                                c(TEXT_MUTED)
                            })
                            .child(self.notice.clone().unwrap_or(status_text)),
                    ),
            )
            .into_any_element()
    }
}

impl Render for LauncherView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("launcher-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .font_family(FONT_UI)
            .bg(c(BG_WINDOW))
            .border_1()
            .border_color(c(BORDER_STRONG))
            .rounded(px(14.0))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(self.render_search_bar(cx))
            .child(hairline_h())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(self.render_results_list(cx))
                    .child(hairline_v())
                    .child(self.render_preview(cx)),
            )
            .child(hairline_h())
            .child(self.render_footer(cx))
    }
}

pub fn is_previewable_image(hit: &SearchHit) -> bool {
    if hit.kind != FileKind::Image {
        return false;
    }
    let p = Path::new(&hit.path);
    if !p.is_file() {
        return false;
    }
    let ext = p
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tiff" | "tif" | "ico" | "svg"
    )
}
