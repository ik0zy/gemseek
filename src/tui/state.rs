//! Pure state machine, keyboard bindings, and mouse hit-testing for `gemseek tui`.
//! Kept free of terminal I/O so every interaction (tabs, search, mouse clicks, drag split,
//! wheel scrolling, modals, settings) is deterministically unit-testable.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::config::{
    DEFAULT_CONCURRENCY, DEFAULT_DAEMON_INTERVAL_SECS, DEFAULT_RPD_LIMIT, DEFAULT_RPM_LIMIT,
    DEFAULT_TPM_LIMIT,
};
use crate::desktop::{
    AppSnapshot, AppTab, DaemonControl, MediaAttachment, PacingUpdate, complete_fs_path,
    expand_tilde, kind_filter_label, next_kind_filter, next_mode,
};
use crate::rate_limit::RateLimitConfig;
use crate::tui::input::{TextEdit, TextInput};
use crate::tui::preview::{
    TextPreview, VisualCacheKey, VisualPreview, VisualPreviewCache, build_text_preview,
    supports_visual_preview,
};
use crate::types::{FileKind, SearchHit, SearchMode};

const TOAST_SECS: u64 = 4;
const DOUBLE_CLICK_MS: u64 = 450;

/// Side-effect action requested by a key, mouse, or paste event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    None,
    RunLocal,
    RunSemantic,
    OpenSelected,
    OpenFolder,
    CopyPath,
    RefreshSnapshot,
    AddWatchFolder(PathBuf),
    RemoveWatchFolder(String),
    TriggerRescan,
    DaemonAction(DaemonControl),
    SaveApiKey(String),
    ClearApiKey,
    SavePacing(PacingUpdate),
    Quit,
}

/// Focused text input on the Settings tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsField {
    ApiKey,
    Rpm,
    Tpm,
    Rpd,
    Interval,
    Concurrency,
}

impl SettingsField {
    pub fn next(self) -> Self {
        match self {
            Self::ApiKey => Self::Rpm,
            Self::Rpm => Self::Tpm,
            Self::Tpm => Self::Rpd,
            Self::Rpd => Self::Interval,
            Self::Interval => Self::Concurrency,
            Self::Concurrency => Self::ApiKey,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::ApiKey => Self::Concurrency,
            Self::Rpm => Self::ApiKey,
            Self::Tpm => Self::Rpm,
            Self::Rpd => Self::Tpm,
            Self::Interval => Self::Rpd,
            Self::Concurrency => Self::Interval,
        }
    }
}

/// Purpose of the interactive filesystem path picker modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathPickerKind {
    WatchFolder,
    MediaAttachment,
}

/// Active floating modal overlay.
#[derive(Debug, Clone)]
pub enum Modal {
    Help,
    PathPicker {
        kind: PathPickerKind,
        input: TextInput,
        candidates: Vec<String>,
        selected_candidate: Option<usize>,
        candidate_scroll: usize,
    },
}

/// Clickable UI target recorded by the renderer on every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickTarget {
    Tab(AppTab),
    ToggleHelp,
    Quit,

    // Search tab
    SearchInput,
    ClearSearch,
    SemanticSearch,
    KindPill(Option<FileKind>),
    ModePill,
    ChunksPill,
    BroadScorePill,
    AttachMedia,
    ClearMedia,
    ResultRow(usize),
    SplitDivider,
    PreviewOpenFile,
    PreviewOpenFolder,
    PreviewCopyPath,
    PreviewToggleExpand,

    // Folders tab
    FolderAdd,
    FolderRescan,
    FolderRefresh,
    WatchRootRow(usize),
    WatchRootRemove(usize),

    // Daemon tab
    DaemonStartRestart,
    DaemonStop,
    DaemonToggleService,
    DaemonRefresh,
    DaemonToggleFollow,

    // Settings tab
    SettingsField(SettingsField),
    SettingsToggleReveal,
    SettingsSaveKey,
    SettingsClearKey,
    SettingsPresetFree,
    SettingsPresetUnlimited,
    SettingsSavePacing,

    // Modals
    ModalBackdrop,
    ModalSurface,
    ModalInput,
    ModalCandidate(usize),
    ModalConfirm,
    ModalCancel,
}

/// Layout regions registered during rendering for exact mouse hit-testing & scrolling.
#[derive(Debug, Default, Clone)]
pub struct HitMap {
    pub clickables: Vec<(Rect, ClickTarget)>,
    pub results_area: Rect,
    pub preview_area: Rect,
    pub folders_area: Rect,
    pub logs_area: Rect,
    pub split_area: Rect,
    pub modal_list_area: Rect,
    pub preview_visual_size: Option<(u16, u16)>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.clickables.clear();
        self.results_area = Rect::default();
        self.preview_area = Rect::default();
        self.folders_area = Rect::default();
        self.logs_area = Rect::default();
        self.split_area = Rect::default();
        self.modal_list_area = Rect::default();
        self.preview_visual_size = None;
    }

    pub fn push(&mut self, rect: Rect, target: ClickTarget) {
        if rect.width > 0 && rect.height > 0 {
            self.clickables.push((rect, target));
        }
    }

    /// Returns the topmost (most recently pushed) target containing `(col, row)`.
    pub fn hit_test(&self, col: u16, row: u16) -> Option<(Rect, ClickTarget)> {
        self.clickables
            .iter()
            .rev()
            .find(|(r, _)| contains(*r, col, row))
            .copied()
    }
}

pub fn contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

/// Full interactive TUI state across all 4 tabs, previews, modals, and mouse drag.
pub struct TuiState {
    pub tab: AppTab,
    pub modal: Option<Modal>,

    // Search state
    pub query: TextInput,
    pub mode: SearchMode,
    pub kind: Option<FileKind>,
    pub chunks_mode: bool,
    pub broad_scores: bool,
    pub media: Option<MediaAttachment>,
    pub hits: Vec<SearchHit>,
    pub selected: usize,
    pub results_scroll: usize,
    pub busy: bool,
    pub split_percent: u16,
    pub preview_expanded: bool,
    pub dragging_split: bool,

    // Live preview state
    pub text_preview: TextPreview,
    pub preview_scroll: u16,
    preview_for: Option<(String, Option<usize>, String)>,
    pub visual_cache: VisualPreviewCache,
    pub visual_loading_key: Option<VisualCacheKey>,

    // Folders tab state
    pub selected_watch_root: usize,
    pub folders_scroll: u16,

    // Daemon tab state
    pub logs_scroll: u16,
    pub logs_follow: bool,

    // Settings tab state
    pub settings_field: SettingsField,
    pub api_key_input: TextInput,
    pub rpm_input: TextInput,
    pub tpm_input: TextInput,
    pub rpd_input: TextInput,
    pub interval_input: TextInput,
    pub concurrency_input: TextInput,
    settings_dirty: bool,

    // Live backend snapshot & notifications
    pub snapshot: Option<AppSnapshot>,
    semantic_key: Option<String>,
    toast: Option<(String, bool, Instant)>,
    last_row_click: Option<(usize, Instant)>,
}

impl TuiState {
    pub fn new(tab: AppTab, mode: SearchMode, initial_query: Option<String>) -> Self {
        Self {
            tab,
            modal: None,
            query: TextInput::new(initial_query.unwrap_or_default()),
            mode,
            kind: None,
            chunks_mode: false,
            broad_scores: false,
            media: None,
            hits: Vec::new(),
            selected: 0,
            results_scroll: 0,
            busy: false,
            split_percent: 43,
            preview_expanded: false,
            dragging_split: false,
            text_preview: TextPreview::default(),
            preview_scroll: 0,
            preview_for: None,
            visual_cache: VisualPreviewCache::default(),
            visual_loading_key: None,
            selected_watch_root: 0,
            folders_scroll: 0,
            logs_scroll: 0,
            logs_follow: true,
            settings_field: SettingsField::ApiKey,
            api_key_input: TextInput::masked(),
            rpm_input: TextInput::new(DEFAULT_RPM_LIMIT.to_string()),
            tpm_input: TextInput::new(DEFAULT_TPM_LIMIT.to_string()),
            rpd_input: TextInput::new(DEFAULT_RPD_LIMIT.to_string()),
            interval_input: TextInput::new(DEFAULT_DAEMON_INTERVAL_SECS.to_string()),
            concurrency_input: TextInput::new(DEFAULT_CONCURRENCY.to_string()),
            settings_dirty: false,
            snapshot: None,
            semantic_key: None,
            toast: None,
            last_row_click: None,
        }
    }

    pub fn apply_snapshot(&mut self, snap: AppSnapshot) {
        if !self.settings_dirty {
            self.rpm_input.set(snap.daemon.rpm_limit.to_string());
            self.tpm_input.set(snap.daemon.tpm_limit.to_string());
            self.rpd_input.set(snap.daemon.rpd_limit.to_string());
            self.interval_input
                .set(snap.daemon.interval_secs.to_string());
            self.concurrency_input
                .set(snap.daemon.concurrency.to_string());
        }
        let max_roots = snap.daemon.watch_roots.len();
        if max_roots == 0 {
            self.selected_watch_root = 0;
        } else {
            self.selected_watch_root = self.selected_watch_root.min(max_roots - 1);
        }
        if self.logs_follow {
            self.logs_scroll = snap.log_lines.len().saturating_sub(1) as u16;
        }
        self.snapshot = Some(snap);
    }

    pub fn semantic_key_now(&self) -> String {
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

    pub fn is_semantic_current(&self) -> bool {
        self.semantic_key.as_deref() == Some(self.semantic_key_now().as_str())
    }

    pub fn selected_hit(&self) -> Option<&SearchHit> {
        self.hits.get(self.selected)
    }

    pub fn set_local_hits(&mut self, hits: Vec<SearchHit>) {
        self.hits = hits;
        self.selected = 0;
        self.results_scroll = 0;
        self.semantic_key = None;
    }

    pub fn set_semantic_hits(&mut self, hits: Vec<SearchHit>, key: String) {
        self.hits = hits;
        self.selected = 0;
        self.results_scroll = 0;
        self.semantic_key = Some(key);
    }

    pub fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), false, Instant::now()));
    }

    pub fn toast_err(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), true, Instant::now()));
    }

    pub fn active_toast(&self) -> Option<(&str, bool)> {
        self.toast
            .as_ref()
            .filter(|(_, _, at)| at.elapsed() < Duration::from_secs(TOAST_SECS))
            .map(|(m, err, _)| (m.as_str(), *err))
    }

    pub fn has_active_toast(&self) -> bool {
        self.active_toast().is_some()
    }

    pub fn clear_expired_toast(&mut self) {
        if let Some((_, _, at)) = &self.toast
            && at.elapsed() >= Duration::from_secs(TOAST_SECS)
        {
            self.toast = None;
        }
    }

    /// Recomputes live text preview when selected result or highlight query changes.
    pub fn refresh_text_preview(&mut self) {
        let want = self.selected_hit().map(|h| {
            (
                h.path.clone(),
                h.line_start,
                self.query.as_str().to_string(),
            )
        });
        if want == self.preview_for {
            return;
        }
        let changed_hit = match (&want, &self.preview_for) {
            (Some((p1, l1, _)), Some((p2, l2, _))) => p1 != p2 || l1 != l2,
            _ => true,
        };
        if let Some(hit) = self.selected_hit() {
            let prev = build_text_preview(hit, self.query.as_str());
            if changed_hit {
                self.preview_scroll = prev.initial_scroll;
            }
            self.text_preview = prev;
        } else {
            self.text_preview = TextPreview::default();
            self.preview_scroll = 0;
        }
        self.preview_for = want;
    }

    /// Returns a visual cache key to request asynchronously if the selected hit supports visual
    /// preview and is not yet cached or already loading.
    pub fn needed_visual_request(
        &self,
        visual_size: Option<(u16, u16)>,
    ) -> Option<(VisualCacheKey, SearchHit)> {
        if self.tab != AppTab::Search {
            return None;
        }
        let (cols, rows) = visual_size?;
        if cols < 8 || rows < 4 {
            return None;
        }
        let hit = self.selected_hit()?;
        if !supports_visual_preview(hit) {
            return None;
        }
        let key = VisualCacheKey {
            path: hit.path.clone(),
            locator: hit.locator.clone(),
            cols,
            rows,
        };
        if self.visual_cache.get(&key).is_some() || self.visual_loading_key.as_ref() == Some(&key) {
            return None;
        }
        Some((key, hit.clone()))
    }

    /// Looks up the cached visual preview for the currently selected hit & viewport size.
    pub fn current_visual_preview(
        &self,
        visual_size: Option<(u16, u16)>,
    ) -> Option<&VisualPreview> {
        let (cols, rows) = visual_size?;
        let hit = self.selected_hit()?;
        let key = VisualCacheKey {
            path: hit.path.clone(),
            locator: hit.locator.clone(),
            cols,
            rows,
        };
        self.visual_cache.get(&key).and_then(|opt| opt.as_ref())
    }

    pub fn switch_tab(&mut self, tab: AppTab) -> TuiAction {
        if self.tab == tab {
            return TuiAction::None;
        }
        self.tab = tab;
        self.dragging_split = false;
        if tab != AppTab::Search {
            TuiAction::RefreshSnapshot
        } else {
            TuiAction::None
        }
    }

    pub fn open_path_picker(&mut self, kind: PathPickerKind) {
        let default_dir = match kind {
            PathPickerKind::WatchFolder => std::env::current_dir()
                .map(|p| {
                    let mut s = p.display().to_string();
                    if !s.ends_with('/') {
                        s.push('/');
                    }
                    s
                })
                .unwrap_or_else(|_| "~/".into()),
            PathPickerKind::MediaAttachment => "~/".into(),
        };
        let mut input = TextInput::new(default_dir);
        let comp = complete_fs_path(
            input.as_str(),
            kind == PathPickerKind::WatchFolder,
            kind == PathPickerKind::MediaAttachment,
        );
        // Ensure cursor sits at the end.
        input.set(input.as_str().to_string());
        self.modal = Some(Modal::PathPicker {
            kind,
            input,
            candidates: comp.candidates,
            selected_candidate: None,
            candidate_scroll: 0,
        });
    }

    fn refresh_modal_candidates(
        kind: PathPickerKind,
        input: &TextInput,
        candidates: &mut Vec<String>,
        selected_candidate: &mut Option<usize>,
        candidate_scroll: &mut usize,
    ) {
        let comp = complete_fs_path(
            input.as_str(),
            kind == PathPickerKind::WatchFolder,
            kind == PathPickerKind::MediaAttachment,
        );
        *candidates = comp.candidates;
        *selected_candidate = None;
        *candidate_scroll = 0;
    }

    fn parent_dir_display(raw: &str) -> String {
        let expanded = expand_tilde(raw);
        let cur = if expanded.is_dir() {
            expanded
        } else {
            expanded.parent().map(PathBuf::from).unwrap_or(expanded)
        };
        let parent = cur.parent().unwrap_or(&cur);
        let mut s = parent.display().to_string();
        if !s.ends_with('/') {
            s.push('/');
        }
        s
    }

    fn confirm_path_modal(&mut self) -> TuiAction {
        let Some(Modal::PathPicker {
            kind,
            input,
            candidates,
            selected_candidate,
            ..
        }) = self.modal.clone()
        else {
            return TuiAction::None;
        };

        let chosen_raw = selected_candidate
            .and_then(|i| candidates.get(i))
            .cloned()
            .unwrap_or_else(|| input.as_str().trim().to_string());

        if chosen_raw == "../" {
            let up = Self::parent_dir_display(input.as_str());
            if let Some(Modal::PathPicker {
                kind,
                input,
                candidates,
                selected_candidate,
                candidate_scroll,
            }) = &mut self.modal
            {
                input.set(up);
                Self::refresh_modal_candidates(
                    *kind,
                    input,
                    candidates,
                    selected_candidate,
                    candidate_scroll,
                );
            }
            return TuiAction::None;
        }

        if chosen_raw.is_empty() {
            self.toast_err("Enter a path first");
            return TuiAction::None;
        }

        let path = expand_tilde(&chosen_raw);
        match kind {
            PathPickerKind::WatchFolder => {
                if !path.exists() {
                    self.toast_err(format!("Path does not exist: {}", path.display()));
                    return TuiAction::None;
                }
                self.modal = None;
                TuiAction::AddWatchFolder(path)
            }
            PathPickerKind::MediaAttachment => {
                if path.is_dir() {
                    // Pressing Enter on a directory descends into it!
                    let mut next_s = chosen_raw;
                    if !next_s.ends_with('/') {
                        next_s.push('/');
                    }
                    if let Some(Modal::PathPicker {
                        kind,
                        input,
                        candidates,
                        selected_candidate,
                        candidate_scroll,
                    }) = &mut self.modal
                    {
                        input.set(next_s);
                        Self::refresh_modal_candidates(
                            *kind,
                            input,
                            candidates,
                            selected_candidate,
                            candidate_scroll,
                        );
                    }
                    return TuiAction::None;
                }
                match MediaAttachment::from_path(path) {
                    Ok(att) => {
                        self.media = Some(att);
                        self.semantic_key = None;
                        self.modal = None;
                        self.toast("Media attached — press Enter to run cross-modal search");
                        TuiAction::None
                    }
                    Err(e) => {
                        self.toast_err(e);
                        TuiAction::None
                    }
                }
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.hits.is_empty() {
            self.selected = 0;
            self.results_scroll = 0;
            return;
        }
        let max = (self.hits.len() - 1) as isize;
        let next = (self.selected as isize + delta).clamp(0, max) as usize;
        self.selected = next;
    }

    fn scroll_preview(&mut self, delta: isize) {
        let max_scroll = self.text_preview.total_lines.saturating_sub(1) as u16;
        let next = (self.preview_scroll as isize + delta).clamp(0, max_scroll as isize) as u16;
        self.preview_scroll = next;
    }

    fn scroll_logs(&mut self, delta: isize) {
        let total = self
            .snapshot
            .as_ref()
            .map(|s| s.log_lines.len())
            .unwrap_or(0);
        let max_scroll = total.saturating_sub(1) as u16;
        let next = (self.logs_scroll as isize + delta).clamp(0, max_scroll as isize) as u16;
        self.logs_scroll = next;
        if delta < 0 {
            self.logs_follow = false;
        } else if next >= max_scroll {
            self.logs_follow = true;
        }
    }

    fn parse_pacing_action(&mut self) -> TuiAction {
        let parse_usize = |b: &TextInput, name: &str| {
            b.as_str()
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("Invalid number for {name}"))
        };
        let parse_u64 = |b: &TextInput, name: &str| {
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
            Ok(update) => {
                self.settings_dirty = false;
                TuiAction::SavePacing(update)
            }
            Err(e) => {
                self.toast_err(e);
                TuiAction::None
            }
        }
    }

    fn active_settings_input(&mut self) -> &mut TextInput {
        match self.settings_field {
            SettingsField::ApiKey => &mut self.api_key_input,
            SettingsField::Rpm => &mut self.rpm_input,
            SettingsField::Tpm => &mut self.tpm_input,
            SettingsField::Rpd => &mut self.rpd_input,
            SettingsField::Interval => &mut self.interval_input,
            SettingsField::Concurrency => &mut self.concurrency_input,
        }
    }

    /// Handles bracketed paste events cleanly into whichever text input is currently active.
    pub fn handle_paste(&mut self, text: &str) -> TuiAction {
        if let Some(Modal::PathPicker {
            kind,
            input,
            candidates,
            selected_candidate,
            candidate_scroll,
        }) = &mut self.modal
        {
            if input.insert_str(text) {
                Self::refresh_modal_candidates(
                    *kind,
                    input,
                    candidates,
                    selected_candidate,
                    candidate_scroll,
                );
            }
            return TuiAction::None;
        }
        if self.modal.is_some() {
            return TuiAction::None;
        }

        match self.tab {
            AppTab::Search => {
                if self.query.insert_str(text) {
                    self.semantic_key = None;
                    TuiAction::RunLocal
                } else {
                    TuiAction::None
                }
            }
            AppTab::Settings => {
                let field = self.settings_field;
                if self.active_settings_input().insert_str(text) && field != SettingsField::ApiKey {
                    self.settings_dirty = true;
                }
                TuiAction::None
            }
            AppTab::Folders | AppTab::Daemon => TuiAction::None,
        }
    }

    /// Handles a keyboard event across modals and all 4 tabs.
    pub fn handle_key(&mut self, key: KeyEvent) -> TuiAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // Universal quit shortcuts
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q')) {
            return TuiAction::Quit;
        }

        // Modal gets exclusive focus when open
        if self.modal.is_some() {
            return self.handle_modal_key(key);
        }

        // Global help & tab switching (`F1`, `Alt+1..4`, `F2..F5`)
        match key.code {
            KeyCode::F(1) => {
                self.modal = Some(Modal::Help);
                return TuiAction::None;
            }
            KeyCode::Char('1') if alt => return self.switch_tab(AppTab::Search),
            KeyCode::Char('2') if alt => return self.switch_tab(AppTab::Folders),
            KeyCode::Char('3') if alt => return self.switch_tab(AppTab::Daemon),
            KeyCode::Char('4') if alt => return self.switch_tab(AppTab::Settings),
            KeyCode::Char('r') if ctrl && self.tab != AppTab::Settings => {
                self.toast("Refreshed");
                return TuiAction::RefreshSnapshot;
            }
            _ => {}
        }

        match self.tab {
            AppTab::Search => self.handle_search_key(key),
            AppTab::Folders => self.handle_folders_key(key),
            AppTab::Daemon => self.handle_daemon_key(key),
            AppTab::Settings => self.handle_settings_key(key),
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) -> TuiAction {
        match &mut self.modal {
            Some(Modal::Help) => {
                if matches!(
                    key.code,
                    KeyCode::Esc
                        | KeyCode::F(1)
                        | KeyCode::Char('?')
                        | KeyCode::Char('q')
                        | KeyCode::Enter
                ) {
                    self.modal = None;
                }
                TuiAction::None
            }
            Some(Modal::PathPicker {
                kind,
                input,
                candidates,
                selected_candidate,
                candidate_scroll,
            }) => {
                let kind = *kind;
                match key.code {
                    KeyCode::Esc => {
                        self.modal = None;
                        TuiAction::None
                    }
                    KeyCode::Enter => self.confirm_path_modal(),
                    KeyCode::Tab => {
                        let comp = complete_fs_path(
                            input.as_str(),
                            kind == PathPickerKind::WatchFolder,
                            kind == PathPickerKind::MediaAttachment,
                        );
                        if let Some(exp) = comp.expanded {
                            input.set(exp);
                            Self::refresh_modal_candidates(
                                kind,
                                input,
                                candidates,
                                selected_candidate,
                                candidate_scroll,
                            );
                        } else if !comp.candidates.is_empty() {
                            let next = match *selected_candidate {
                                None => 0,
                                Some(i) => (i + 1) % comp.candidates.len(),
                            };
                            *candidates = comp.candidates;
                            *selected_candidate = Some(next);
                            if next < *candidate_scroll {
                                *candidate_scroll = next;
                            }
                            if let Some(sel) = candidates.get(next)
                                && sel != "../"
                            {
                                input.set(sel.clone());
                            }
                        }
                        TuiAction::None
                    }
                    KeyCode::Down => {
                        if !candidates.is_empty() {
                            let next = match *selected_candidate {
                                None => 0,
                                Some(i) => (i + 1).min(candidates.len() - 1),
                            };
                            *selected_candidate = Some(next);
                            if next >= *candidate_scroll + 8 {
                                *candidate_scroll = next.saturating_sub(7);
                            }
                        }
                        TuiAction::None
                    }
                    KeyCode::Up => {
                        if let Some(i) = *selected_candidate {
                            let next = i.checked_sub(1);
                            *selected_candidate = next;
                            if let Some(n) = next
                                && n < *candidate_scroll
                            {
                                *candidate_scroll = n;
                            }
                        }
                        TuiAction::None
                    }
                    _ => {
                        if input.handle_key(key) == TextEdit::Changed {
                            Self::refresh_modal_candidates(
                                kind,
                                input,
                                candidates,
                                selected_candidate,
                                candidate_scroll,
                            );
                        }
                        TuiAction::None
                    }
                }
            }
            None => TuiAction::None,
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> TuiAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Esc => TuiAction::Quit,
            KeyCode::Char('l') if ctrl => {
                self.query.clear();
                self.media = None;
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            KeyCode::Char('t') if ctrl => {
                self.mode = next_mode(self.mode);
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            KeyCode::Char('g') if ctrl => {
                self.chunks_mode = !self.chunks_mode;
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            KeyCode::Char('b') if ctrl => {
                self.broad_scores = !self.broad_scores;
                self.semantic_key = None;
                let msg = if self.broad_scores {
                    "Score filter: ALL SCORES (min-score 0)"
                } else {
                    "Score filter: SMART NOISE FILTER"
                };
                self.toast(msg);
                TuiAction::RunLocal
            }
            KeyCode::Char('f') if ctrl => {
                self.open_path_picker(PathPickerKind::MediaAttachment);
                TuiAction::None
            }
            KeyCode::Char('e') if ctrl => {
                self.preview_expanded = !self.preview_expanded;
                TuiAction::None
            }
            KeyCode::Char('o') if ctrl => TuiAction::OpenFolder,
            KeyCode::Char('y') if ctrl => TuiAction::CopyPath,
            KeyCode::Char('n') if ctrl => {
                self.move_selection(1);
                TuiAction::None
            }
            KeyCode::Char('p') if ctrl => {
                self.move_selection(-1);
                TuiAction::None
            }
            KeyCode::Up if alt => {
                self.scroll_preview(-3);
                TuiAction::None
            }
            KeyCode::Down if alt => {
                self.scroll_preview(3);
                TuiAction::None
            }
            KeyCode::PageUp => {
                self.scroll_preview(-12);
                TuiAction::None
            }
            KeyCode::PageDown => {
                self.scroll_preview(12);
                TuiAction::None
            }
            KeyCode::Up => {
                self.move_selection(-1);
                TuiAction::None
            }
            KeyCode::Down => {
                self.move_selection(1);
                TuiAction::None
            }
            KeyCode::Tab => {
                self.kind = next_kind_filter(self.kind, true);
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            KeyCode::BackTab => {
                self.kind = next_kind_filter(self.kind, false);
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            KeyCode::Enter => {
                let has_input = !self.query.as_str().trim().is_empty() || self.media.is_some();
                let wants_semantic = (self.mode != SearchMode::Keyword || self.media.is_some())
                    && has_input
                    && !self.is_semantic_current();
                if wants_semantic {
                    TuiAction::RunSemantic
                } else if !self.hits.is_empty() {
                    TuiAction::OpenSelected
                } else {
                    TuiAction::None
                }
            }
            _ => match self.query.handle_key(key) {
                TextEdit::Changed => {
                    self.semantic_key = None;
                    TuiAction::RunLocal
                }
                TextEdit::CursorMoved | TextEdit::Ignored => TuiAction::None,
            },
        }
    }

    fn handle_folders_key(&mut self, key: KeyEvent) -> TuiAction {
        let count = self
            .snapshot
            .as_ref()
            .map(|s| s.daemon.watch_roots.len())
            .unwrap_or(0);
        match key.code {
            KeyCode::Esc => self.switch_tab(AppTab::Search),
            KeyCode::Char('q') => TuiAction::Quit,
            KeyCode::Char('?') => {
                self.modal = Some(Modal::Help);
                TuiAction::None
            }
            KeyCode::Char('1') => self.switch_tab(AppTab::Search),
            KeyCode::Char('2') => TuiAction::None,
            KeyCode::Char('3') => self.switch_tab(AppTab::Daemon),
            KeyCode::Char('4') => self.switch_tab(AppTab::Settings),
            KeyCode::Char('a') => {
                self.open_path_picker(PathPickerKind::WatchFolder);
                TuiAction::None
            }
            KeyCode::Char('r') => TuiAction::TriggerRescan,
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(root) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.daemon.watch_roots.get(self.selected_watch_root))
                {
                    TuiAction::RemoveWatchFolder(root.path.clone())
                } else {
                    TuiAction::None
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_watch_root = self.selected_watch_root.saturating_sub(1);
                if (self.selected_watch_root as u16) < self.folders_scroll {
                    self.folders_scroll = self.selected_watch_root as u16;
                }
                TuiAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if count > 0 {
                    self.selected_watch_root = (self.selected_watch_root + 1).min(count - 1);
                    if self.selected_watch_root > self.folders_scroll as usize + 3 {
                        self.folders_scroll = (self.selected_watch_root - 3) as u16;
                    }
                }
                TuiAction::None
            }
            _ => TuiAction::None,
        }
    }

    fn handle_daemon_key(&mut self, key: KeyEvent) -> TuiAction {
        match key.code {
            KeyCode::Esc => self.switch_tab(AppTab::Search),
            KeyCode::Char('q') => TuiAction::Quit,
            KeyCode::Char('?') => {
                self.modal = Some(Modal::Help);
                TuiAction::None
            }
            KeyCode::Char('1') => self.switch_tab(AppTab::Search),
            KeyCode::Char('2') => self.switch_tab(AppTab::Folders),
            KeyCode::Char('3') => TuiAction::None,
            KeyCode::Char('4') => self.switch_tab(AppTab::Settings),
            KeyCode::Char('s') => TuiAction::DaemonAction(DaemonControl::StartOrRestart),
            KeyCode::Char('x') => TuiAction::DaemonAction(DaemonControl::Stop),
            KeyCode::Char('i') => {
                let installed = self.snapshot.as_ref().is_some_and(|s| s.systemd_installed);
                TuiAction::DaemonAction(if installed {
                    DaemonControl::UninstallService
                } else {
                    DaemonControl::InstallService
                })
            }
            KeyCode::Char('r') => TuiAction::RefreshSnapshot,
            KeyCode::Char('f') => {
                self.logs_follow = !self.logs_follow;
                if self.logs_follow
                    && let Some(snap) = &self.snapshot
                {
                    self.logs_scroll = snap.log_lines.len().saturating_sub(1) as u16;
                }
                TuiAction::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_logs(-1);
                TuiAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_logs(1);
                TuiAction::None
            }
            KeyCode::PageUp => {
                self.scroll_logs(-15);
                TuiAction::None
            }
            KeyCode::PageDown => {
                self.scroll_logs(15);
                TuiAction::None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.logs_scroll = 0;
                self.logs_follow = false;
                TuiAction::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.logs_follow = true;
                if let Some(snap) = &self.snapshot {
                    self.logs_scroll = snap.log_lines.len().saturating_sub(1) as u16;
                }
                TuiAction::None
            }
            _ => TuiAction::None,
        }
    }

    fn handle_settings_key(&mut self, key: KeyEvent) -> TuiAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.switch_tab(AppTab::Search),
            KeyCode::Tab => {
                self.settings_field = self.settings_field.next();
                TuiAction::None
            }
            KeyCode::BackTab => {
                self.settings_field = self.settings_field.prev();
                TuiAction::None
            }
            KeyCode::Char('r') if ctrl => {
                self.api_key_input.toggle_reveal();
                TuiAction::None
            }
            KeyCode::Enter => {
                if self.settings_field == SettingsField::ApiKey {
                    let raw = self.api_key_input.as_str().to_string();
                    TuiAction::SaveApiKey(raw)
                } else {
                    self.parse_pacing_action()
                }
            }
            _ => {
                let field = self.settings_field;
                if self.active_settings_input().handle_key(key) == TextEdit::Changed
                    && field != SettingsField::ApiKey
                {
                    self.settings_dirty = true;
                }
                TuiAction::None
            }
        }
    }

    /// Handles mouse clicks, double-clicks, split-pane dragging, and scroll wheel across all tabs.
    pub fn handle_mouse(&mut self, mouse: MouseEvent, hitmap: &HitMap) -> TuiAction {
        let col = mouse.column;
        let row = mouse.row;

        match mouse.kind {
            MouseEventKind::Drag(MouseButton::Left) if self.dragging_split => {
                if hitmap.split_area.width >= 30 {
                    let rel = col.saturating_sub(hitmap.split_area.x) as u32;
                    let pct = ((rel * 100) / hitmap.split_area.width as u32).clamp(24, 72) as u16;
                    self.split_percent = pct;
                }
                return TuiAction::None;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging_split = false;
                return TuiAction::None;
            }
            MouseEventKind::ScrollUp => return self.handle_wheel(col, row, -1, hitmap),
            MouseEventKind::ScrollDown => return self.handle_wheel(col, row, 1, hitmap),
            MouseEventKind::Down(MouseButton::Left) => {}
            _ => return TuiAction::None,
        }

        let Some((rect, target)) = hitmap.hit_test(col, row) else {
            return TuiAction::None;
        };

        match target {
            ClickTarget::ModalBackdrop => {
                self.modal = None;
                TuiAction::None
            }
            ClickTarget::ModalSurface => TuiAction::None,
            ClickTarget::ModalCancel => {
                self.modal = None;
                TuiAction::None
            }
            ClickTarget::ModalConfirm => self.confirm_path_modal(),
            ClickTarget::ModalInput => {
                if let Some(Modal::PathPicker { input, .. }) = &mut self.modal {
                    let inner_col = col.saturating_sub(rect.x + 1) as usize;
                    let w = rect.width.saturating_sub(2) as usize;
                    input.click_at(inner_col, w);
                }
                TuiAction::None
            }
            ClickTarget::ModalCandidate(idx) => {
                let mut picked_dir = false;
                if let Some(Modal::PathPicker {
                    kind,
                    input,
                    candidates,
                    selected_candidate,
                    candidate_scroll,
                }) = &mut self.modal
                    && let Some(cand) = candidates.get(idx).cloned()
                {
                    if cand == "../" {
                        let up = Self::parent_dir_display(input.as_str());
                        input.set(up);
                        picked_dir = true;
                        Self::refresh_modal_candidates(
                            *kind,
                            input,
                            candidates,
                            selected_candidate,
                            candidate_scroll,
                        );
                    } else {
                        *selected_candidate = Some(idx);
                        input.set(cand.clone());
                        if cand.ends_with('/') {
                            picked_dir = true;
                            Self::refresh_modal_candidates(
                                *kind,
                                input,
                                candidates,
                                selected_candidate,
                                candidate_scroll,
                            );
                        }
                    }
                }
                if !picked_dir
                    && matches!(
                        self.modal,
                        Some(Modal::PathPicker {
                            kind: PathPickerKind::MediaAttachment,
                            ..
                        })
                    )
                {
                    return self.confirm_path_modal();
                }
                TuiAction::None
            }

            ClickTarget::Tab(tab) => self.switch_tab(tab),
            ClickTarget::ToggleHelp => {
                self.modal = Some(Modal::Help);
                TuiAction::None
            }
            ClickTarget::Quit => TuiAction::Quit,

            ClickTarget::SearchInput => {
                let inner_col = col.saturating_sub(rect.x) as usize;
                self.query.click_at(inner_col, rect.width as usize);
                TuiAction::None
            }
            ClickTarget::ClearSearch => {
                self.query.clear();
                self.media = None;
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            ClickTarget::SemanticSearch => {
                if self.query.as_str().trim().is_empty() && self.media.is_none() {
                    self.toast("Type a query or attach media first");
                    TuiAction::None
                } else {
                    TuiAction::RunSemantic
                }
            }
            ClickTarget::KindPill(kind) => {
                self.kind = kind;
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            ClickTarget::ModePill => {
                self.mode = next_mode(self.mode);
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            ClickTarget::ChunksPill => {
                self.chunks_mode = !self.chunks_mode;
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            ClickTarget::BroadScorePill => {
                self.broad_scores = !self.broad_scores;
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            ClickTarget::AttachMedia => {
                self.open_path_picker(PathPickerKind::MediaAttachment);
                TuiAction::None
            }
            ClickTarget::ClearMedia => {
                self.media = None;
                self.semantic_key = None;
                TuiAction::RunLocal
            }
            ClickTarget::ResultRow(idx) => {
                if idx >= self.hits.len() {
                    return TuiAction::None;
                }
                let now = Instant::now();
                let is_double = self.last_row_click.is_some_and(|(prev_idx, at)| {
                    prev_idx == idx && at.elapsed() <= Duration::from_millis(DOUBLE_CLICK_MS)
                });
                self.selected = idx;
                self.last_row_click = Some((idx, now));
                if is_double {
                    self.last_row_click = None;
                    TuiAction::OpenSelected
                } else {
                    TuiAction::None
                }
            }
            ClickTarget::SplitDivider => {
                self.dragging_split = true;
                TuiAction::None
            }
            ClickTarget::PreviewOpenFile => TuiAction::OpenSelected,
            ClickTarget::PreviewOpenFolder => TuiAction::OpenFolder,
            ClickTarget::PreviewCopyPath => TuiAction::CopyPath,
            ClickTarget::PreviewToggleExpand => {
                self.preview_expanded = !self.preview_expanded;
                TuiAction::None
            }

            ClickTarget::FolderAdd => {
                self.open_path_picker(PathPickerKind::WatchFolder);
                TuiAction::None
            }
            ClickTarget::FolderRescan => TuiAction::TriggerRescan,
            ClickTarget::FolderRefresh => {
                self.toast("Refreshed");
                TuiAction::RefreshSnapshot
            }
            ClickTarget::WatchRootRow(idx) => {
                self.selected_watch_root = idx;
                TuiAction::None
            }
            ClickTarget::WatchRootRemove(idx) => {
                if let Some(root) = self
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.daemon.watch_roots.get(idx))
                {
                    TuiAction::RemoveWatchFolder(root.path.clone())
                } else {
                    TuiAction::None
                }
            }

            ClickTarget::DaemonStartRestart => {
                TuiAction::DaemonAction(DaemonControl::StartOrRestart)
            }
            ClickTarget::DaemonStop => TuiAction::DaemonAction(DaemonControl::Stop),
            ClickTarget::DaemonToggleService => {
                let installed = self.snapshot.as_ref().is_some_and(|s| s.systemd_installed);
                TuiAction::DaemonAction(if installed {
                    DaemonControl::UninstallService
                } else {
                    DaemonControl::InstallService
                })
            }
            ClickTarget::DaemonRefresh => {
                self.toast("Refreshed");
                TuiAction::RefreshSnapshot
            }
            ClickTarget::DaemonToggleFollow => {
                self.logs_follow = !self.logs_follow;
                if self.logs_follow
                    && let Some(snap) = &self.snapshot
                {
                    self.logs_scroll = snap.log_lines.len().saturating_sub(1) as u16;
                }
                TuiAction::None
            }

            ClickTarget::SettingsField(field) => {
                self.settings_field = field;
                let inner_col = col.saturating_sub(rect.x + 2) as usize;
                let w = rect.width.saturating_sub(3) as usize;
                self.active_settings_input().click_at(inner_col, w);
                TuiAction::None
            }
            ClickTarget::SettingsToggleReveal => {
                self.api_key_input.toggle_reveal();
                TuiAction::None
            }
            ClickTarget::SettingsSaveKey => {
                let raw = self.api_key_input.as_str().to_string();
                TuiAction::SaveApiKey(raw)
            }
            ClickTarget::SettingsClearKey => TuiAction::ClearApiKey,
            ClickTarget::SettingsPresetFree => {
                self.rpm_input.set(DEFAULT_RPM_LIMIT.to_string());
                self.tpm_input.set(DEFAULT_TPM_LIMIT.to_string());
                self.rpd_input.set(DEFAULT_RPD_LIMIT.to_string());
                self.settings_dirty = true;
                self.toast("Loaded Free Tier defaults — click Save & Apply");
                TuiAction::None
            }
            ClickTarget::SettingsPresetUnlimited => {
                self.rpm_input.set("0");
                self.tpm_input.set("0");
                self.rpd_input.set("0");
                self.settings_dirty = true;
                self.toast("Loaded Unlimited (0/0/0) — click Save & Apply");
                TuiAction::None
            }
            ClickTarget::SettingsSavePacing => self.parse_pacing_action(),
        }
    }

    fn handle_wheel(&mut self, col: u16, row: u16, dir: isize, hitmap: &HitMap) -> TuiAction {
        if let Some(Modal::PathPicker {
            candidates,
            candidate_scroll,
            ..
        }) = &mut self.modal
        {
            if contains(hitmap.modal_list_area, col, row) && !candidates.is_empty() {
                let max_off = candidates.len().saturating_sub(1);
                let next =
                    (*candidate_scroll as isize + dir * 2).clamp(0, max_off as isize) as usize;
                *candidate_scroll = next;
            }
            return TuiAction::None;
        }
        if self.modal.is_some() {
            return TuiAction::None;
        }
        match self.tab {
            AppTab::Search => {
                if contains(hitmap.preview_area, col, row) {
                    self.scroll_preview(dir * 3);
                } else if contains(hitmap.results_area, col, row) {
                    self.move_selection(dir);
                }
            }
            AppTab::Folders => {
                if contains(hitmap.folders_area, col, row) {
                    let next = (self.folders_scroll as isize + dir * 2).max(0) as u16;
                    self.folders_scroll = next;
                }
            }
            AppTab::Daemon => {
                if contains(hitmap.logs_area, col, row) {
                    self.scroll_logs(dir * 3);
                }
            }
            AppTab::Settings => {}
        }
        TuiAction::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(state: &mut TuiState, code: KeyCode) -> TuiAction {
        state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(state: &mut TuiState, c: char) -> TuiAction {
        state.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn alt(state: &mut TuiState, c: char) -> TuiAction {
        state.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT))
    }

    fn left_click(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn hit(name: &str) -> SearchHit {
        SearchHit {
            path: format!("/tmp/{name}"),
            rel_path: name.to_string(),
            kind: FileKind::Text,
            locator: "L1".to_string(),
            line_start: None,
            line_end: None,
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            snippet: format!("snippet {name}\nline 2\nline 3\nline 4\nline 5"),
            score: 0.5,
            vector_score: Some(0.65),
            keyword_rank: Some(1),
            matching_chunks: 1,
        }
    }

    #[test]
    fn enter_runs_one_semantic_search_then_opens() {
        let mut s = TuiState::new(AppTab::Search, SearchMode::Hybrid, Some("sourdough".into()));
        s.set_local_hits(vec![hit("a.md"), hit("b.md")]);
        assert_eq!(press(&mut s, KeyCode::Enter), TuiAction::RunSemantic);
        let key = s.semantic_key_now();
        s.set_semantic_hits(vec![hit("a.md")], key);
        assert_eq!(press(&mut s, KeyCode::Enter), TuiAction::OpenSelected);

        press(&mut s, KeyCode::Char('s'));
        assert_eq!(press(&mut s, KeyCode::Enter), TuiAction::RunSemantic);
    }

    #[test]
    fn keyword_mode_and_empty_query_never_call_api() {
        let mut s = TuiState::new(AppTab::Search, SearchMode::Keyword, Some("needle".into()));
        s.set_local_hits(vec![hit("a.md")]);
        assert_eq!(press(&mut s, KeyCode::Enter), TuiAction::OpenSelected);

        let mut empty = TuiState::new(AppTab::Search, SearchMode::Hybrid, None);
        assert_eq!(press(&mut empty, KeyCode::Enter), TuiAction::None);
    }

    #[test]
    fn tab_cycles_kind_and_ctrl_shortcuts_toggle_modes() {
        let mut s = TuiState::new(AppTab::Search, SearchMode::Hybrid, None);
        assert_eq!(press(&mut s, KeyCode::Tab), TuiAction::RunLocal);
        assert_eq!(s.kind, Some(FileKind::Text));
        press(&mut s, KeyCode::BackTab);
        assert_eq!(s.kind, None);
        assert_eq!(ctrl(&mut s, 't'), TuiAction::RunLocal);
        assert_eq!(s.mode, SearchMode::Vector);
        assert_eq!(ctrl(&mut s, 'g'), TuiAction::RunLocal);
        assert!(s.chunks_mode);
        assert_eq!(ctrl(&mut s, 'b'), TuiAction::RunLocal);
        assert!(s.broad_scores);
    }

    #[test]
    fn mouse_clicks_switch_tabs_select_rows_double_click_opens_and_wheel_scrolls() {
        let mut s = TuiState::new(AppTab::Search, SearchMode::Hybrid, Some("demo".into()));
        s.set_local_hits(vec![hit("first.md"), hit("second.md")]);
        s.refresh_text_preview();

        let mut hm = HitMap::default();
        hm.push(Rect::new(10, 0, 10, 1), ClickTarget::Tab(AppTab::Daemon));
        hm.push(Rect::new(0, 4, 40, 2), ClickTarget::ResultRow(0));
        hm.push(Rect::new(0, 6, 40, 2), ClickTarget::ResultRow(1));
        hm.push(Rect::new(40, 4, 1, 10), ClickTarget::SplitDivider);
        hm.results_area = Rect::new(0, 4, 40, 10);
        hm.preview_area = Rect::new(41, 4, 50, 10);
        hm.split_area = Rect::new(0, 4, 100, 10);

        // Single click selects row 1
        assert_eq!(s.handle_mouse(left_click(5, 6), &hm), TuiAction::None);
        assert_eq!(s.selected, 1);

        // Immediate second click on same row opens file
        assert_eq!(
            s.handle_mouse(left_click(5, 6), &hm),
            TuiAction::OpenSelected
        );

        // Wheel over preview scrolls preview
        let wheel_down = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 55,
            row: 6,
            modifiers: KeyModifiers::NONE,
        };
        s.handle_mouse(wheel_down, &hm);
        assert!(s.preview_scroll > 0);

        // Dragging divider updates split_percent
        s.handle_mouse(left_click(40, 6), &hm);
        assert!(s.dragging_split);
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 60,
            row: 6,
            modifiers: KeyModifiers::NONE,
        };
        s.handle_mouse(drag, &hm);
        assert_eq!(s.split_percent, 60);

        // Clicking Daemon tab switches tab and triggers snapshot refresh
        assert_eq!(
            s.handle_mouse(left_click(12, 0), &hm),
            TuiAction::RefreshSnapshot
        );
        assert_eq!(s.tab, AppTab::Daemon);

        // Alt+1 returns to Search
        assert_eq!(alt(&mut s, '1'), TuiAction::None);
        assert_eq!(s.tab, AppTab::Search);
    }

    #[test]
    fn settings_presets_and_validation() {
        let mut s = TuiState::new(AppTab::Settings, SearchMode::Hybrid, None);
        let mut hm = HitMap::default();
        hm.push(Rect::new(0, 0, 12, 1), ClickTarget::SettingsPresetUnlimited);
        hm.push(Rect::new(15, 0, 12, 1), ClickTarget::SettingsSavePacing);

        s.handle_mouse(left_click(2, 0), &hm);
        assert_eq!(s.rpm_input.as_str(), "0");
        assert_eq!(s.rpd_input.as_str(), "0");

        let act = s.handle_mouse(left_click(18, 0), &hm);
        assert!(matches!(
            act,
            TuiAction::SavePacing(PacingUpdate {
                rate: RateLimitConfig {
                    rpm: 0,
                    tpm: 0,
                    rpd: 0
                },
                ..
            })
        ));
    }
}
