//! Full-featured native desktop workspace (`gemseek-gui`).
//! Redesigned around GNOME Libadwaita Dark (Blue Accent) × Zed principles:
//! full-height sidebar split view, circular Adwaita window controls, `Adwaita Sans` /
//! `Adwaita Mono` typography, generous spacing, borderless segmented filters, and boxed cards.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gemseek::config::{DEFAULT_RPD_LIMIT, DEFAULT_RPM_LIMIT, DEFAULT_TPM_LIMIT, resolve_api_key};
use gemseek::db::Db;
use gemseek::desktop::{format_bytes, kind_filter_label, next_kind_filter, next_mode};
use gemseek::gemini::GeminiClient;
use gemseek::rate_limit::RateLimitConfig;
use gemseek::search::{SearchOptions, run_search, search_with_vector};
use gemseek::types::{FileKind, SearchHit, SearchMode};
use gpui::{
    AnyElement, AsyncApp, ClipboardItem, Context, FocusHandle, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, PathPromptOptions, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, WeakEntity, Window, div, px,
};

use crate::state::{
    AppSnapshot, AppTab, DaemonControl, MediaAttachment, PacingUpdate, add_watch_folder,
    clear_api_key, ensure_visual_thumbnail, format_eta_long, invalidate_progress_cache,
    is_previewable_image_path, load_snapshot, load_snapshot_light, open_existing_parent_folder,
    open_existing_path, preview_text_for_hit, remove_watch_folder, run_daemon_control,
    save_api_key, save_pacing_settings, trigger_rescan,
};
use crate::text_input::{InputEdit, TextBuffer};
use crate::theme::{
    ACCENT, ACCENT_TEXT, BG_CARD, BG_ELEVATED, BG_HOVER, BG_SELECTED, BG_SIDEBAR, BG_WINDOW,
    BORDER, BORDER_STRONG, CLOSE_HOVER, FONT_MONO, FONT_UI, STATUS_OK, STATUS_WARN, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY, c, daemon_status_color, hairline_h, hairline_v, key_hint,
    progress_bar, status_dot,
};

mod daemon;
mod folders;
mod search;
mod settings;

const WORKSPACE_LIMIT: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActiveField {
    Search,
    ApiKey,
    Rpm,
    Tpm,
    Rpd,
    Interval,
    Concurrency,
}

pub struct WorkspaceView {
    pub(super) db_path: PathBuf,
    pub(super) config_path: PathBuf,
    pub(super) req_model: Option<String>,
    pub(super) req_dim: Option<usize>,
    pub(super) rt: Arc<tokio::runtime::Runtime>,
    pub(super) focus_handle: FocusHandle,
    pub(super) results_scroll: ScrollHandle,
    pub(super) logs_scroll: ScrollHandle,

    pub(super) tab: AppTab,
    pub(super) active_field: ActiveField,

    // Search state
    pub(super) query: TextBuffer,
    pub(super) mode: SearchMode,
    pub(super) kind: Option<FileKind>,
    pub(super) chunks_mode: bool,
    pub(super) broad_scores: bool,
    pub(super) media: Option<MediaAttachment>,
    pub(super) hits: Vec<SearchHit>,
    pub(super) selected: usize,
    pub(super) preview_text: String,
    pub(super) preview_file_size: Option<String>,
    pub(super) preview_for: Option<(String, Option<usize>)>,
    pub(super) thumb_path: Option<PathBuf>,
    pub(super) thumb_seq: u64,
    pub(super) searching: bool,
    pub(super) search_seq: u64,
    pub(super) semantic_key: Option<String>,
    pub(super) last_row_click: Option<(usize, Instant)>,

    // Settings buffers
    pub(super) api_key_input: TextBuffer,
    pub(super) rpm_input: TextBuffer,
    pub(super) tpm_input: TextBuffer,
    pub(super) rpd_input: TextBuffer,
    pub(super) interval_input: TextBuffer,
    pub(super) concurrency_input: TextBuffer,
    pub(super) settings_dirty: bool,

    // Live snapshot, logs follow & toast
    pub(super) snapshot: Option<AppSnapshot>,
    pub(super) logs_follow: bool,
    pub(super) banner: Option<(String, bool)>,
    pub(super) poll_generation: u64,
}

impl WorkspaceView {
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
        let (rpm, tpm, rpd, interval, conc) = match &snapshot {
            Some(s) => (
                s.daemon.rpm_limit.to_string(),
                s.daemon.tpm_limit.to_string(),
                s.daemon.rpd_limit.to_string(),
                s.daemon.interval_secs.to_string(),
                s.daemon.concurrency.to_string(),
            ),
            None => (
                DEFAULT_RPM_LIMIT.to_string(),
                DEFAULT_TPM_LIMIT.to_string(),
                DEFAULT_RPD_LIMIT.to_string(),
                "60".into(),
                "4".into(),
            ),
        };

        let mut view = Self {
            db_path,
            config_path,
            req_model,
            req_dim,
            rt,
            focus_handle,
            results_scroll: ScrollHandle::new(),
            logs_scroll: ScrollHandle::new(),
            tab: AppTab::Search,
            active_field: ActiveField::Search,
            query: TextBuffer::default(),
            mode: SearchMode::Hybrid,
            kind: None,
            chunks_mode: false,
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
            last_row_click: None,
            api_key_input: TextBuffer::masked(),
            rpm_input: TextBuffer::new(rpm),
            tpm_input: TextBuffer::new(tpm),
            rpd_input: TextBuffer::new(rpd),
            interval_input: TextBuffer::new(interval),
            concurrency_input: TextBuffer::new(conc),
            settings_dirty: false,
            snapshot,
            logs_follow: true,
            banner: None,
            poll_generation: 0,
        };
        view.refresh_snapshot(cx);
        view
    }

    pub(super) fn set_banner(&mut self, msg: impl Into<String>, is_err: bool) {
        self.banner = Some((msg.into(), is_err));
    }

    fn switch_tab(&mut self, tab: AppTab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.active_field = match tab {
            AppTab::Search => ActiveField::Search,
            AppTab::Settings => ActiveField::ApiKey,
            _ => ActiveField::Search,
        };
        self.refresh_snapshot(cx);
        if tab == AppTab::Daemon {
            self.start_daemon_polling(cx);
        } else {
            self.poll_generation = self.poll_generation.wrapping_add(1);
        }
        cx.notify();
    }

    fn start_daemon_polling(&mut self, cx: &mut Context<Self>) {
        self.poll_generation = self.poll_generation.wrapping_add(1);
        let poll_gen = self.poll_generation;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            loop {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.poll_generation != poll_gen || this.tab != AppTab::Daemon {
                            return false;
                        }
                        this.refresh_snapshot(cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn refresh_snapshot(&mut self, cx: &mut Context<Self>) {
        let db_path = self.db_path.clone();
        let config_path = self.config_path.clone();
        let req_model = self.req_model.clone();
        let req_dim = self.req_dim;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    load_snapshot(&db_path, &config_path, req_model.as_deref(), req_dim)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(snap) = res {
                    if !this.settings_dirty {
                        this.rpm_input.set(snap.daemon.rpm_limit.to_string());
                        this.tpm_input.set(snap.daemon.tpm_limit.to_string());
                        this.rpd_input.set(snap.daemon.rpd_limit.to_string());
                        this.interval_input
                            .set(snap.daemon.interval_secs.to_string());
                        this.concurrency_input
                            .set(snap.daemon.concurrency.to_string());
                    }
                    let log_count = snap.log_lines.len();
                    this.snapshot = Some(snap);
                    if this.logs_follow && log_count > 0 {
                        this.logs_scroll.scroll_to_item(log_count - 1);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn current_semantic_key(&self) -> String {
        let media_s = self
            .media
            .as_ref()
            .map(|m| m.path().to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}\u{1}{media_s}",
            self.query.as_str().trim(),
            self.mode,
            kind_filter_label(self.kind),
            self.chunks_mode,
            self.broad_scores
        )
    }

    pub(super) fn selected_hit(&self) -> Option<&SearchHit> {
        self.hits.get(self.selected)
    }

    pub(super) fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        let want = self.selected_hit().map(|h| (h.path.clone(), h.line_start));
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
        if hit.kind == FileKind::Image && is_previewable_image_path(Path::new(&hit.path)) {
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
            self.results_scroll.scroll_to_item(self.selected);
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
            limit: WORKSPACE_LIMIT,
            chunks: self.chunks_mode,
            min_score: if self.broad_scores { Some(0.0) } else { None },
        }
    }

    pub(super) fn trigger_local_search(&mut self, cx: &mut Context<Self>) {
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        self.searching = false;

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
            limit: WORKSPACE_LIMIT,
            chunks: self.chunks_mode,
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
                    Err(e) => this.set_banner(e, true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn trigger_semantic_search(&mut self, cx: &mut Context<Self>) {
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
        self.banner = None;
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
                        "No Gemini API key configured. Add one in Settings.".to_string()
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
                            this.set_banner(
                                "No semantic matches above noise threshold (toggle All Scores / Ctrl+B).",
                                false,
                            );
                        }
                        this.refresh_preview(cx);
                    }
                    Err(e) => this.set_banner(e, true),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn pick_media_attachment(&mut self, cx: &mut Context<Self>) {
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
                            this.set_banner("Media attached — press Enter to search.", false);
                        }
                        Err(e) => this.set_banner(e, true),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn pick_watch_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select folder to watch and index".into()),
        });
        let db_path = self.db_path.clone();
        let req_model = self.req_model.clone();
        let req_dim = self.req_dim;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            if let Ok(Ok(Some(mut paths))) = rx.await
                && let Some(folder) = paths.pop()
            {
                let res = cx
                    .background_executor()
                    .spawn(async move {
                        add_watch_folder(&db_path, req_model.as_deref(), req_dim, &folder)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(msg) => this.set_banner(msg, false),
                        Err(e) => this.set_banner(e, true),
                    }
                    this.refresh_snapshot(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn remove_folder(&mut self, folder: String, cx: &mut Context<Self>) {
        let db_path = self.db_path.clone();
        let req_model = self.req_model.clone();
        let req_dim = self.req_dim;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    remove_watch_folder(&db_path, req_model.as_deref(), req_dim, &folder)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(msg) => this.set_banner(msg, false),
                    Err(e) => this.set_banner(e, true),
                }
                this.refresh_snapshot(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn trigger_daemon_rescan(&mut self, cx: &mut Context<Self>) {
        match trigger_rescan(&self.db_path, self.req_model.as_deref(), self.req_dim) {
            Ok(msg) => self.set_banner(msg, false),
            Err(e) => self.set_banner(e, true),
        }
        self.refresh_snapshot(cx);
        cx.notify();
    }

    pub(super) fn run_daemon_action(&mut self, action: DaemonControl, cx: &mut Context<Self>) {
        let db_path = self.db_path.clone();
        let config_path = self.config_path.clone();
        let req_model = self.req_model.clone();
        let req_dim = self.req_dim;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    run_daemon_control(
                        action,
                        &db_path,
                        &config_path,
                        req_model.as_deref(),
                        req_dim,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(msg) => this.set_banner(msg, false),
                    Err(e) => this.set_banner(e, true),
                }
                this.refresh_snapshot(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_key_action(&mut self, cx: &mut Context<Self>) {
        match save_api_key(&self.config_path, self.api_key_input.as_str()) {
            Ok(msg) => {
                self.api_key_input.clear();
                self.set_banner(msg, false);
                self.refresh_snapshot(cx);
            }
            Err(e) => self.set_banner(e, true),
        }
        cx.notify();
    }

    pub(super) fn clear_key_action(&mut self, cx: &mut Context<Self>) {
        match clear_api_key(&self.config_path) {
            Ok(msg) => {
                self.set_banner(msg, false);
                self.refresh_snapshot(cx);
            }
            Err(e) => self.set_banner(e, true),
        }
        cx.notify();
    }

    pub(super) fn save_pacing_action(&mut self, cx: &mut Context<Self>) {
        let parse_usize = |b: &TextBuffer, name: &str| {
            b.as_str()
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("Invalid number for {name}"))
        };
        let parse_u64 = |b: &TextBuffer, name: &str| {
            b.as_str()
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("Invalid number for {name}"))
        };

        let parsed = (|| -> Result<PacingUpdate, String> {
            Ok(PacingUpdate {
                rate: RateLimitConfig {
                    rpm: parse_usize(&self.rpm_input, "RPM")?,
                    tpm: parse_u64(&self.tpm_input, "TPM")?,
                    rpd: parse_usize(&self.rpd_input, "RPD")?,
                },
                interval_secs: parse_u64(&self.interval_input, "Interval")?,
                concurrency: parse_usize(&self.concurrency_input, "Concurrency")?,
            })
        })();

        match parsed {
            Err(e) => {
                self.set_banner(e, true);
                cx.notify();
            }
            Ok(update) => {
                self.settings_dirty = false;
                let db_path = self.db_path.clone();
                let req_model = self.req_model.clone();
                let req_dim = self.req_dim;
                cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            save_pacing_settings(&db_path, req_model.as_deref(), req_dim, update)
                        })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        match res {
                            Ok(msg) => this.set_banner(msg, false),
                            Err(e) => this.set_banner(e, true),
                        }
                        this.refresh_snapshot(cx);
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let alt = ks.modifiers.alt;
        let shift = ks.modifiers.shift;

        if ks.key == "f11" {
            window.toggle_fullscreen();
            return;
        }
        if (ctrl || alt) && matches!(ks.key.as_str(), "1" | "2" | "3" | "4") {
            let next = match ks.key.as_str() {
                "1" => AppTab::Search,
                "2" => AppTab::Folders,
                "3" => AppTab::Daemon,
                _ => AppTab::Settings,
            };
            self.switch_tab(next, cx);
            return;
        }
        if ctrl && ks.key == "q" {
            cx.quit();
            return;
        }

        match self.tab {
            AppTab::Search => self.handle_search_key(ev, ctrl, shift, cx),
            AppTab::Settings => self.handle_settings_key(ev, cx),
            AppTab::Folders | AppTab::Daemon => {
                if ctrl && ks.key == "r" {
                    invalidate_progress_cache();
                    self.refresh_snapshot(cx);
                }
            }
        }
    }

    fn handle_search_key(
        &mut self,
        ev: &KeyDownEvent,
        ctrl: bool,
        shift: bool,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        match ks.key.as_str() {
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
            "escape" => {
                if !self.query.is_empty() || self.media.is_some() {
                    self.query.clear();
                    self.media = None;
                    self.semantic_key = None;
                    self.trigger_local_search(cx);
                }
                return;
            }
            "enter" => {
                let needs_semantic = (self.mode != SearchMode::Keyword || self.media.is_some())
                    && (!self.query.as_str().trim().is_empty() || self.media.is_some())
                    && self.semantic_key.as_deref() != Some(self.current_semantic_key().as_str());
                if needs_semantic {
                    self.trigger_semantic_search(cx);
                } else if let Some(hit) = self.selected_hit() {
                    match open_existing_path(Path::new(&hit.path)) {
                        Ok(()) => self.set_banner("Opened file", false),
                        Err(msg) => self.set_banner(msg, true),
                    }
                    cx.notify();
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
                    self.set_banner(
                        if self.broad_scores {
                            "Score filter: All Scores (min-score 0)"
                        } else {
                            "Score filter: Smart"
                        },
                        false,
                    );
                    cx.notify();
                    return;
                }
                "g" => {
                    self.chunks_mode = !self.chunks_mode;
                    self.semantic_key = None;
                    self.trigger_local_search(cx);
                    return;
                }
                "f" => {
                    self.pick_media_attachment(cx);
                    return;
                }
                "o" => {
                    if let Some(hit) = self.selected_hit() {
                        match open_existing_parent_folder(Path::new(&hit.path)) {
                            Ok(()) => self.set_banner("Opened folder", false),
                            Err(msg) => self.set_banner(msg, true),
                        }
                        cx.notify();
                    }
                    return;
                }
                "y" => {
                    if let Some(hit) = self.selected_hit() {
                        cx.write_to_clipboard(ClipboardItem::new_string(hit.path.clone()));
                        self.set_banner("Copied full path", false);
                        cx.notify();
                    }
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

    fn handle_settings_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ctrl = ev.keystroke.modifiers.control || ev.keystroke.modifiers.platform;
        if ctrl && ev.keystroke.key == "r" {
            self.api_key_input.toggle_reveal();
            cx.notify();
            return;
        }
        if ev.keystroke.key == "tab" {
            let shift = ev.keystroke.modifiers.shift;
            self.active_field = if shift {
                match self.active_field {
                    ActiveField::ApiKey => ActiveField::Concurrency,
                    ActiveField::Rpm => ActiveField::ApiKey,
                    ActiveField::Tpm => ActiveField::Rpm,
                    ActiveField::Rpd => ActiveField::Tpm,
                    ActiveField::Interval => ActiveField::Rpd,
                    ActiveField::Concurrency => ActiveField::Interval,
                    _ => ActiveField::ApiKey,
                }
            } else {
                match self.active_field {
                    ActiveField::ApiKey => ActiveField::Rpm,
                    ActiveField::Rpm => ActiveField::Tpm,
                    ActiveField::Tpm => ActiveField::Rpd,
                    ActiveField::Rpd => ActiveField::Interval,
                    ActiveField::Interval => ActiveField::Concurrency,
                    _ => ActiveField::ApiKey,
                }
            };
            cx.notify();
            return;
        }
        if ev.keystroke.key == "enter" {
            if self.active_field == ActiveField::ApiKey {
                self.save_key_action(cx);
            } else {
                self.save_pacing_action(cx);
            }
            return;
        }

        let clip = cx.read_from_clipboard().and_then(|c| c.text());
        let field = self.active_field;
        let buf = match field {
            ActiveField::ApiKey => &mut self.api_key_input,
            ActiveField::Rpm => &mut self.rpm_input,
            ActiveField::Tpm => &mut self.tpm_input,
            ActiveField::Rpd => &mut self.rpd_input,
            ActiveField::Interval => &mut self.interval_input,
            ActiveField::Concurrency => &mut self.concurrency_input,
            ActiveField::Search => return,
        };
        let edit = buf.handle_key_down(ev, clip.as_deref());
        if edit == InputEdit::Changed && field != ActiveField::ApiKey {
            self.settings_dirty = true;
        }
        if edit != InputEdit::None {
            cx.notify();
        }
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let nav_item =
            |id: &'static str, shortcut: &'static str, label: &'static str, target: AppTab| {
                let active = self.tab == target;
                div()
                    .id(id)
                    .w_full()
                    .px(px(12.0))
                    .py(px(9.0))
                    .rounded(px(8.0))
                    .bg(if active {
                        c(BG_SELECTED)
                    } else {
                        c(BG_SIDEBAR)
                    })
                    .hover(move |s| {
                        if active {
                            s.bg(c(BG_SELECTED))
                        } else {
                            s.bg(c(BG_HOVER))
                        }
                    })
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switch_tab(target, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active {
                                c(TEXT_PRIMARY)
                            } else {
                                c(TEXT_SECONDARY)
                            })
                            .child(label),
                    )
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(if active {
                                c(ACCENT_TEXT)
                            } else {
                                c(TEXT_MUTED)
                            })
                            .child(shortcut),
                    )
            };

        let (rpd_ratio, rpd_text, db_text, files_text, folder_prog) = match &self.snapshot {
            Some(s) => {
                let lim = s.daemon.rpd_limit.max(1) as f32;
                let ratio = (s.daemon.daily_calls_count as f32 / lim).min(1.0);
                let files: usize = s.status.files_by_kind.values().sum();
                let files_lbl = if files == 1 { "file" } else { "files" };
                let fp = if !s.daemon.watch_roots.is_empty() && !s.progress.limited_by.is_empty() {
                    let p = &s.progress;
                    let done = p.remaining_chunks == 0;
                    let lbl = if done {
                        "100% · synced".to_string()
                    } else {
                        format!("{:.0}% · ~{}", p.percent, format_eta_long(p.eta_secs))
                    };
                    Some((p.percent / 100.0, lbl, done))
                } else {
                    None
                };
                (
                    ratio,
                    format!("{}/{}", s.daemon.daily_calls_count, s.daemon.rpd_limit),
                    format_bytes(s.status.db_size_bytes),
                    format!("{files} {files_lbl}"),
                    fp,
                )
            }
            None => (0.0, "0/950".into(), "0 B".into(), "0 files".into(), None),
        };

        let mut summary_card = div()
            .w_full()
            .p(px(12.0))
            .rounded(px(10.0))
            .bg(c(BG_WINDOW))
            .border_1()
            .border_color(c(BORDER))
            .flex()
            .flex_col()
            .gap(px(9.0));

        if let Some((ratio, lbl, done)) = folder_prog {
            summary_card = summary_card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(11.5))
                            .child(div().text_color(c(TEXT_SECONDARY)).child("Indexing"))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if done { c(STATUS_OK) } else { c(ACCENT_TEXT) })
                                    .child(lbl),
                            ),
                    )
                    .child(progress_bar(ratio, if done { STATUS_OK } else { ACCENT })),
            );
        }

        summary_card = summary_card
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(11.5))
                            .child(div().text_color(c(TEXT_SECONDARY)).child("Daily RPD"))
                            .child(
                                div()
                                    .font_family(FONT_MONO)
                                    .text_color(c(TEXT_SECONDARY))
                                    .child(rpd_text),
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
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .text_size(px(11.0))
                    .text_color(c(TEXT_MUTED))
                    .child(files_text)
                    .child(db_text),
            );

        div()
            .w(px(232.0))
            .h_full()
            .flex_shrink_0()
            .bg(c(BG_SIDEBAR))
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        // Full-height Libadwaita sidebar brand header (draggable)
                        div()
                            .w_full()
                            .h(px(52.0))
                            .px(px(16.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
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
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT_PRIMARY))
                                    .child("Gemseek"),
                            ),
                    )
                    .child(
                        div()
                            .px(px(10.0))
                            .pt(px(4.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(nav_item("nav-search", "^1", "Search", AppTab::Search))
                            .child(nav_item("nav-folders", "^2", "Folders", AppTab::Folders))
                            .child(nav_item("nav-daemon", "^3", "Daemon", AppTab::Daemon))
                            .child(nav_item("nav-settings", "^4", "Settings", AppTab::Settings)),
                    ),
            )
            .child(div().p(px(12.0)).child(summary_card))
            .into_any_element()
    }

    fn render_headerbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let title = match self.tab {
            AppTab::Search => "Search",
            AppTab::Folders => "Folders & Index",
            AppTab::Daemon => "Daemon & Usage",
            AppTab::Settings => "Settings",
        };
        let (dot_col, daemon_summary) = match &self.snapshot {
            Some(s) => {
                let st = if s.daemon.running {
                    s.daemon.state.as_str()
                } else {
                    "stopped"
                };
                (
                    daemon_status_color(s.daemon.running, &s.daemon.state),
                    st.to_string(),
                )
            }
            None => (TEXT_MUTED, "offline".into()),
        };

        div()
            .w_full()
            .h(px(52.0))
            .px(px(20.0))
            .bg(c(BG_WINDOW))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.start_window_move();
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(TEXT_PRIMARY))
                            .child(title),
                    )
                    .child(
                        div()
                            .id("header-daemon-pill")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded_full()
                            .bg(c(BG_CARD))
                            .hover(|s| s.bg(c(BG_HOVER)))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.switch_tab(AppTab::Daemon, cx);
                            }))
                            .child(status_dot(dot_col))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(c(TEXT_SECONDARY))
                                    .child(daemon_summary),
                            ),
                    ),
            )
            .child(
                // Authentic GNOME Adwaita circular window buttons
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(adw_win_btn("win-min", "−", false, |window, _| {
                        window.minimize_window();
                    }))
                    .child(adw_win_btn("win-full", "□", false, |window, _| {
                        window.toggle_fullscreen();
                    }))
                    .child(adw_win_btn("win-close", "×", true, |_, cx| cx.quit())),
            )
            .into_any_element()
    }

    fn render_footer(&self) -> AnyElement {
        let banner_el: AnyElement = match &self.banner {
            Some((msg, is_err)) => div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if *is_err {
                    c(STATUS_WARN)
                } else {
                    c(ACCENT_TEXT)
                })
                .child(msg.clone())
                .into_any_element(),
            None => div().into_any_element(),
        };

        div()
            .w_full()
            .h(px(34.0))
            .px(px(18.0))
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
                    .child(key_hint("^1–4", "Switch View"))
                    .child(key_hint("↵", "Search / Open"))
                    .child(key_hint("^F", "Attach Media"))
                    .child(key_hint("F11", "Fullscreen")),
            )
            .child(banner_el)
            .into_any_element()
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_full = window.is_fullscreen();
        let content = match self.tab {
            AppTab::Search => self.render_search_tab(cx),
            AppTab::Folders => self.render_folders_tab(cx),
            AppTab::Daemon => self.render_daemon_tab(cx),
            AppTab::Settings => self.render_settings_tab(cx),
        };

        let mut root = div()
            .id("workspace-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .font_family(FONT_UI)
            .bg(c(BG_WINDOW))
            .overflow_hidden()
            .flex()
            .flex_row();

        if !is_full {
            root = root
                .border_1()
                .border_color(c(BORDER_STRONG))
                .rounded(px(12.0));
        }

        root.child(self.render_sidebar(cx))
            .child(hairline_v())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(self.render_headerbar(cx))
                    .child(div().flex_1().min_h_0().w_full().child(content))
                    .child(hairline_h())
                    .child(self.render_footer()),
            )
    }
}

fn adw_win_btn(
    id: &'static str,
    label: &'static str,
    is_close: bool,
    action: impl Fn(&mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let hover_bg = if is_close { CLOSE_HOVER } else { BG_HOVER };
    div()
        .id(id)
        .w(px(28.0))
        .h(px(28.0))
        .rounded_full()
        .bg(c(BG_ELEVATED))
        .hover(move |s| s.bg(c(hover_bg)).text_color(c(TEXT_PRIMARY)))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_size(px(13.0))
        .line_height(gpui::relative(1.0))
        .text_color(c(TEXT_SECONDARY))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| action(window, cx))
        .child(label)
        .into_any_element()
}
