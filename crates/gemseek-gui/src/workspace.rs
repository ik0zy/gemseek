//! Full-featured native desktop workspace (`gemseek-gui`).
//! Redesigned around GNOME Libadwaita Dark (Blue Accent) × Zed principles:
//! full-height sidebar split view, circular Adwaita window controls, `Adwaita Sans` /
//! `Adwaita Mono` typography, generous spacing, borderless segmented filters, and boxed cards.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gemseek::config::{
    DEFAULT_RPD_LIMIT, DEFAULT_RPM_LIMIT, DEFAULT_TPM_LIMIT, resolve_api_key,
};
use gemseek::db::Db;
use gemseek::desktop::{
    format_bytes, format_eta, kind_filter_label, next_kind_filter, next_mode, score_label,
};
use gemseek::gemini::GeminiClient;
use gemseek::rate_limit::RateLimitConfig;
use gemseek::search::{SearchOptions, run_search, search_with_vector};
use gemseek::types::{FileKind, SearchHit, SearchMode};
use gpui::{
    AnyElement, AsyncApp, ClipboardItem, Context, FocusHandle, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ObjectFit, ParentElement, PathPromptOptions, Render,
    ScrollHandle, StatefulInteractiveElement, Styled, StyledImage, WeakEntity, Window, div, img,
    px,
};

use crate::launcher::is_previewable_image;
use crate::state::{
    AppSnapshot, AppTab, DaemonControl, MediaAttachment, PacingUpdate, add_watch_folder,
    clear_api_key, ensure_visual_thumbnail, format_eta_long, format_relative_age,
    invalidate_progress_cache, key_source_label, load_snapshot, load_snapshot_light,
    open_existing_parent_folder, open_existing_path, preview_text_for_hit, remove_watch_folder,
    run_daemon_control, save_api_key, save_pacing_settings, trigger_rescan,
};
use crate::text_input::{InputEdit, TextBuffer};
use crate::theme::{
    ACCENT, ACCENT_HOVER, ACCENT_TEXT, ACCENT_TINT, BG_CARD, BG_ELEVATED, BG_HOVER, BG_INPUT,
    BG_SELECTED, BG_SIDEBAR, BG_WINDOW, BORDER, BORDER_STRONG, CLOSE_HOVER, FONT_MONO, FONT_UI,
    STATUS_ERR, STATUS_OK, STATUS_WARN, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, c,
    daemon_status_color, hairline_h, hairline_v, key_hint, kind_badge, kind_color, kind_dot,
    progress_bar, section_heading, split_rel_path, status_dot,
};

const WORKSPACE_LIMIT: usize = 50;
const DOUBLE_CLICK_MS: u64 = 450;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    Search,
    ApiKey,
    Rpm,
    Tpm,
    Rpd,
    Interval,
    Concurrency,
}

pub struct WorkspaceView {
    db_path: PathBuf,
    config_path: PathBuf,
    req_model: Option<String>,
    req_dim: Option<usize>,
    rt: Arc<tokio::runtime::Runtime>,
    focus_handle: FocusHandle,
    results_scroll: ScrollHandle,
    logs_scroll: ScrollHandle,

    tab: AppTab,
    active_field: ActiveField,

    // Search state
    query: TextBuffer,
    mode: SearchMode,
    kind: Option<FileKind>,
    chunks_mode: bool,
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
    last_row_click: Option<(usize, Instant)>,

    // Settings buffers
    api_key_input: TextBuffer,
    rpm_input: TextBuffer,
    tpm_input: TextBuffer,
    rpd_input: TextBuffer,
    interval_input: TextBuffer,
    concurrency_input: TextBuffer,
    settings_dirty: bool,

    // Live snapshot, logs follow & toast
    snapshot: Option<AppSnapshot>,
    logs_follow: bool,
    banner: Option<(String, bool)>,
    poll_generation: u64,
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

    fn set_banner(&mut self, msg: impl Into<String>, is_err: bool) {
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

    fn refresh_snapshot(&mut self, cx: &mut Context<Self>) {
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

    fn current_semantic_key(&self) -> String {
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

    fn trigger_local_search(&mut self, cx: &mut Context<Self>) {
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

    fn pick_watch_folder(&mut self, cx: &mut Context<Self>) {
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

    fn remove_folder(&mut self, folder: String, cx: &mut Context<Self>) {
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

    fn trigger_daemon_rescan(&mut self, cx: &mut Context<Self>) {
        match trigger_rescan(&self.db_path, self.req_model.as_deref(), self.req_dim) {
            Ok(msg) => self.set_banner(msg, false),
            Err(e) => self.set_banner(e, true),
        }
        self.refresh_snapshot(cx);
        cx.notify();
    }

    fn run_daemon_action(&mut self, action: DaemonControl, cx: &mut Context<Self>) {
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

    fn save_key_action(&mut self, cx: &mut Context<Self>) {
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

    fn clear_key_action(&mut self, cx: &mut Context<Self>) {
        match clear_api_key(&self.config_path) {
            Ok(msg) => {
                self.set_banner(msg, false);
                self.refresh_snapshot(cx);
            }
            Err(e) => self.set_banner(e, true),
        }
        cx.notify();
    }

    fn save_pacing_action(&mut self, cx: &mut Context<Self>) {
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
        let nav_item = |id: &'static str, shortcut: &'static str, label: &'static str, target: AppTab| {
            let active = self.tab == target;
            div()
                .id(id)
                .w_full()
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(8.0))
                .bg(if active { c(BG_SELECTED) } else { c(BG_SIDEBAR) })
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
                (daemon_status_color(s.daemon.running, &s.daemon.state), st.to_string())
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

    fn render_search_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        // 1. Sleek single recessed search well + borderless segmented filter strip
        let mut input_well = div()
            .w_full()
            .h(px(44.0))
            .px(px(14.0))
            .rounded(px(10.0))
            .bg(c(BG_INPUT))
            .border_1()
            .border_color(if self.searching { c(ACCENT) } else { c(BORDER_STRONG) })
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
                                prev == idx && at.elapsed() <= Duration::from_millis(DOUBLE_CLICK_MS)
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

    fn render_folders_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut inner = div()
            .w_full()
            .max_w(px(860.0))
            .flex_shrink_0()
            .pb(px(16.0))
            .flex()
            .flex_col()
            .gap(px(22.0));

        // Top actions row
        inner = inner.child(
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
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(c(TEXT_MUTED))
                                .child("Watched folders, indexing completion ETA, and indexed files."),
                        ),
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
                format!("Est. ~{} remaining ({})", format_eta_long(p.eta_secs), p.limited_by)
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
                    .child("No watched folders yet. Click + Add Folder to start background indexing."),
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
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(c(TEXT_MUTED))
                                            .child(format!(
                                                "PDF {}p · Audio {}s · Video {}s · Prune {}",
                                                root.pdf_pages,
                                                root.audio_secs,
                                                root.video_secs,
                                                if root.prune { "on" } else { "off" }
                                            )),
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
                            .child(
                                div()
                                    .text_color(c(TEXT_SECONDARY))
                                    .child(format!(
                                        "{:.1}% · {}/{} files",
                                        rp.percent, rp.indexed_files, rp.total_files
                                    )),
                            )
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

    fn render_daemon_tab(&self, cx: &mut Context<Self>) -> AnyElement {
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
                .child(div().text_color(c(TEXT_MUTED)).child("Loading daemon status…"))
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
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(c(TEXT_MUTED))
                                .child({
                                    let scan_s = d
                                        .last_scan_at
                                        .map(|ts| format!(" · last scan {}", format_relative_age(ts)))
                                        .unwrap_or_default();
                                    format!(
                                        "{} RPM · {} TPM · {} RPD · conc {}{scan_s}",
                                        d.rpm_limit, d.tpm_limit, d.rpd_limit, d.concurrency
                                    )
                                }),
                        ),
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
            let file_ratio = if tot > 0 { cur as f32 / tot as f32 } else { 0.0 };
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
                metrics = metrics.child(
                    div()
                        .text_size(px(12.5))
                        .text_color(c(STATUS_WARN))
                        .child(format!("Resumes in {} — {reason}", format_eta(resume_at - now))),
                );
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
                        .child(section_heading("Recent Daemon Logs (auto-refreshes every 3s)"))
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

    fn render_settings_tab(&self, cx: &mut Context<Self>) -> AnyElement {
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
                        .child(section_heading("Rate Limiting & Daemon Pacing (0 = Unlimited)"))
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
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .child(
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
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(c(TEXT_MUTED))
                        .child("Quick Launcher: Alt+Space (gemseek-gui --launcher) · Fullscreen: F11"),
                ),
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
