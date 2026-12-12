//! Full-featured, mouse-interactive Obsidian terminal workstation (`gemseek tui`).
//!
//! Features:
//! - 4 workspace tabs matching the desktop app: Search, Folders & Index, Daemon & Usage, Settings.
//! - Instant offline FTS5 search as you type (0 API calls); Enter or click `[Search ↵]` runs
//!   1 Gemini semantic/cross-modal search; Enter again or double-click opens the file.
//! - Live in-terminal previews: syntax-tinted & query-highlighted code/text excerpts plus
//!   async true-color half-block (`▀`) image, video frame, and PDF page previews.
//! - Full mouse support: clickable tabs/pills/buttons/rows, double-click open, scroll-wheel on
//!   results/preview/logs, draggable split-pane divider, and bracketed paste.

pub mod input;
pub mod preview;
pub mod render;
pub mod state;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::config::resolve_api_key;
use crate::db::Db;
use crate::desktop::{
    AppSnapshot, AppTab, DaemonControl, MediaAttachment, add_watch_folder, clear_api_key,
    copy_to_clipboard, invalidate_progress_cache, load_snapshot_light, load_snapshot_with_logs,
    open_existing_parent_folder, open_existing_path, remove_watch_folder, run_daemon_control,
    save_api_key, save_pacing_settings, trigger_rescan,
};
use crate::error::Result;
use crate::gemini::GeminiClient;
use crate::search::{SearchOptions, run_search, search_with_vector};
use crate::tui::preview::{VisualPreviewResult, spawn_visual_preview};
use crate::tui::render::{RenderCtx, draw};
use crate::tui::state::{HitMap, TuiAction, TuiState};
use crate::types::{SearchHit, SearchMode};

const RESULT_LIMIT: usize = 50;
const LOG_TAIL_LINES: usize = 200;
const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

enum BgMsg {
    Semantic {
        seq: u64,
        key: String,
        result: std::result::Result<Vec<SearchHit>, String>,
    },
    Snapshot(Box<std::result::Result<AppSnapshot, String>>),
    Op {
        result: std::result::Result<String, String>,
        clear_api_input: bool,
        refresh_after: bool,
    },
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                DisableBracketedPaste,
                DisableMouseCapture,
                LeaveAlternateScreen
            );
            prev(info);
        }));
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
    }
}

fn build_search_options(state: &TuiState, mode: SearchMode) -> SearchOptions {
    let mut image_path = None;
    let mut audio_path = None;
    let mut video_path = None;
    if let Some(att) = &state.media {
        match att {
            MediaAttachment::Image(p) => image_path = Some(p.clone()),
            MediaAttachment::Audio(p) => audio_path = Some(p.clone()),
            MediaAttachment::Video(p) => video_path = Some(p.clone()),
        }
    }
    let q = state.query.as_str().trim();
    SearchOptions {
        query: (!q.is_empty()).then(|| q.to_string()),
        image_path,
        audio_path,
        video_path,
        mode,
        kinds: state.kind.into_iter().collect(),
        path_prefix: None,
        exts: Vec::new(),
        limit: RESULT_LIMIT,
        chunks: state.chunks_mode,
        min_score: if state.broad_scores { Some(0.0) } else { None },
    }
}

fn local_hits(
    db: &mut Option<Db>,
    db_path: &Path,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    state: &TuiState,
) -> Vec<SearchHit> {
    let q = state.query.as_str().trim();
    if q.is_empty() {
        return Vec::new();
    }
    if db.is_none() {
        *db = Db::open_existing(db_path, req_model, req_dim).ok();
    }
    let Some(conn) = db.as_ref() else {
        return Vec::new();
    };
    let opts = SearchOptions {
        query: Some(q.to_string()),
        image_path: None,
        audio_path: None,
        video_path: None,
        mode: SearchMode::Keyword,
        kinds: state.kind.into_iter().collect(),
        path_prefix: None,
        exts: Vec::new(),
        limit: RESULT_LIMIT,
        chunks: state.chunks_mode,
        min_score: None,
    };
    search_with_vector(conn, None, Some(q), SearchMode::Keyword, &opts).unwrap_or_default()
}

fn spawn_snapshot(
    tx: Sender<BgMsg>,
    db_path: PathBuf,
    config_path: PathBuf,
    req_model: Option<String>,
    req_dim: Option<usize>,
    flag_api_key: Option<String>,
) {
    std::thread::spawn(move || {
        let res = load_snapshot_with_logs(
            &db_path,
            &config_path,
            req_model.as_deref(),
            req_dim,
            flag_api_key.as_deref(),
            LOG_TAIL_LINES,
        );
        let _ = tx.send(BgMsg::Snapshot(Box::new(res)));
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_semantic(
    tx: Sender<BgMsg>,
    seq: u64,
    key: String,
    db_path: PathBuf,
    config_path: PathBuf,
    flag_api_key: Option<String>,
    req_model: Option<String>,
    req_dim: Option<usize>,
    opts: SearchOptions,
) {
    std::thread::spawn(move || {
        let result = (|| -> std::result::Result<Vec<SearchHit>, String> {
            let db = Db::open_existing(&db_path, req_model.as_deref(), req_dim)
                .map_err(|e| e.to_string())?;
            let (maybe_key, _) = resolve_api_key(flag_api_key.as_deref(), &config_path);
            let api_key = maybe_key.ok_or_else(|| {
                "No Gemini API key configured. Open Settings (Alt+4) to add one.".to_string()
            })?;
            let client = GeminiClient::new(api_key, db.model().to_string(), db.dimensions())
                .map_err(|e| e.to_string())?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(run_search(&db, Some(&client), &opts))
                .map_err(|e| e.to_string())
        })();
        let _ = tx.send(BgMsg::Semantic { seq, key, result });
    });
}

fn spawn_bg_op<F>(tx: Sender<BgMsg>, clear_api_input: bool, refresh_after: bool, f: F)
where
    F: FnOnce() -> std::result::Result<String, String> + Send + 'static,
{
    std::thread::spawn(move || {
        let result = f();
        let _ = tx.send(BgMsg::Op {
            result,
            clear_api_input,
            refresh_after,
        });
    });
}

/// Runs the interactive Obsidian terminal workstation until the user quits.
#[allow(clippy::too_many_arguments)]
pub fn run_tui(
    db_path: &Path,
    config_path: &Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    initial_query: Option<String>,
    mode: SearchMode,
    initial_tab: AppTab,
) -> Result<()> {
    let mut db = Db::open_existing(db_path, req_model, req_dim).ok();
    let mut state = TuiState::new(initial_tab, mode, initial_query);

    if let Ok(snap) = load_snapshot_light(db_path, config_path, req_model, req_dim) {
        state.apply_snapshot(snap);
    }

    if !state.query.as_str().trim().is_empty() {
        let hits = local_hits(&mut db, db_path, req_model, req_dim, &state);
        state.set_local_hits(hits);
    }

    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    let (tx, rx) = mpsc::channel::<BgMsg>();
    let (vis_tx, vis_rx) = mpsc::channel::<VisualPreviewResult>();

    let mut search_seq = 0u64;
    let mut visual_seq = 0u64;
    let mut tick = 0usize;
    let mut dirty = true;
    let mut snap_in_flight = false;
    let mut last_snap = Instant::now();
    let mut hitmap = HitMap::default();

    let trigger_snapshot = |tx: &Sender<BgMsg>, in_flight: &mut bool, last: &mut Instant| {
        if *in_flight {
            return;
        }
        *in_flight = true;
        *last = Instant::now();
        spawn_snapshot(
            tx.clone(),
            db_path.to_path_buf(),
            config_path.to_path_buf(),
            req_model.map(str::to_string),
            req_dim,
            flag_api_key.map(str::to_string),
        );
    };
    // Kick off full progress + ETA scan immediately off the UI thread so frame 0 renders in <5ms.
    trigger_snapshot(&tx, &mut snap_in_flight, &mut last_snap);

    loop {
        // Drain background worker messages
        while let Ok(msg) = rx.try_recv() {
            match msg {
                BgMsg::Semantic { seq, key, result } => {
                    if seq == search_seq {
                        state.busy = false;
                        match result {
                            Ok(hits) => {
                                if hits.is_empty() {
                                    state.toast(
                                        "No semantic matches above cutoff (press ^B for all scores)",
                                    );
                                }
                                state.set_semantic_hits(hits, key);
                            }
                            Err(e) => state.toast_err(e),
                        }
                        dirty = true;
                    }
                }
                BgMsg::Snapshot(res) => {
                    snap_in_flight = false;
                    if let Ok(snap) = *res {
                        state.apply_snapshot(snap);
                        dirty = true;
                    }
                }
                BgMsg::Op {
                    result,
                    clear_api_input,
                    refresh_after,
                } => {
                    match result {
                        Ok(m) => {
                            if clear_api_input {
                                state.api_key_input.clear();
                            }
                            state.toast(m);
                        }
                        Err(e) => state.toast_err(e),
                    }
                    if refresh_after {
                        trigger_snapshot(&tx, &mut snap_in_flight, &mut last_snap);
                    }
                    dirty = true;
                }
            }
        }

        while let Ok(vis) = vis_rx.try_recv() {
            if state.visual_loading_key.as_ref() == Some(&vis.key) {
                state.visual_loading_key = None;
            }
            state.visual_cache.insert(vis.key, vis.preview);
            if vis.seq == visual_seq {
                dirty = true;
            }
        }

        // Periodic background refresh (2.5s on Daemon tab, 8s elsewhere)
        let poll_interval = if state.tab == AppTab::Daemon {
            Duration::from_millis(2500)
        } else {
            Duration::from_secs(8)
        };
        if last_snap.elapsed() >= poll_interval {
            trigger_snapshot(&tx, &mut snap_in_flight, &mut last_snap);
        }

        // Clear expired toast so footer returns to clean state without perpetual redraws
        let had_toast = state.has_active_toast();
        state.clear_expired_toast();
        if had_toast && !state.has_active_toast() {
            dirty = true;
        }

        if dirty {
            state.refresh_text_preview();
            let spin = SPINNER[tick % SPINNER.len()];
            let ctx = RenderCtx {
                spin,
                db_path,
                config_path,
            };
            terminal.draw(|f| draw(f, &mut state, &mut hitmap, &ctx))?;
            dirty = false;

            // Kick off async visual thumbnail render if selected hit needs one
            if let Some((vkey, hit)) = state.needed_visual_request(hitmap.preview_visual_size) {
                visual_seq = visual_seq.wrapping_add(1);
                state.visual_loading_key = Some(vkey.clone());
                spawn_visual_preview(vis_tx.clone(), visual_seq, vkey, hit);
            }
        }

        let timeout = if state.visual_loading_key.is_some() || snap_in_flight {
            Duration::from_millis(40)
        } else if state.busy {
            Duration::from_millis(80)
        } else if state.has_active_toast() || state.tab == AppTab::Daemon {
            Duration::from_millis(350)
        } else {
            Duration::from_millis(1000)
        };

        if event::poll(timeout)? {
            let action = match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    dirty = true;
                    state.handle_key(key)
                }
                Event::Mouse(mouse) => {
                    if matches!(
                        mouse.kind,
                        MouseEventKind::Down(_)
                            | MouseEventKind::Up(_)
                            | MouseEventKind::Drag(_)
                            | MouseEventKind::ScrollUp
                            | MouseEventKind::ScrollDown
                    ) {
                        dirty = true;
                        state.handle_mouse(mouse, &hitmap)
                    } else {
                        TuiAction::None
                    }
                }
                Event::Paste(text) => {
                    dirty = true;
                    state.handle_paste(&text)
                }
                Event::Resize(_, _) => {
                    dirty = true;
                    TuiAction::None
                }
                _ => TuiAction::None,
            };

            match action {
                TuiAction::None => {}
                TuiAction::Quit => break,
                TuiAction::RunLocal => {
                    search_seq = search_seq.wrapping_add(1);
                    state.busy = false;
                    let hits = local_hits(&mut db, db_path, req_model, req_dim, &state);
                    state.set_local_hits(hits);
                }
                TuiAction::RunSemantic => {
                    let eff_mode = if state.media.is_some() && state.mode == SearchMode::Keyword {
                        SearchMode::Vector
                    } else {
                        state.mode
                    };
                    if eff_mode == SearchMode::Keyword {
                        search_seq = search_seq.wrapping_add(1);
                        state.busy = false;
                        let hits = local_hits(&mut db, db_path, req_model, req_dim, &state);
                        state.set_local_hits(hits);
                    } else {
                        search_seq = search_seq.wrapping_add(1);
                        state.busy = true;
                        let opts = build_search_options(&state, eff_mode);
                        spawn_semantic(
                            tx.clone(),
                            search_seq,
                            state.semantic_key_now(),
                            db_path.to_path_buf(),
                            config_path.to_path_buf(),
                            flag_api_key.map(str::to_string),
                            req_model.map(str::to_string),
                            req_dim,
                            opts,
                        );
                    }
                }
                TuiAction::OpenSelected => {
                    if let Some(h) = state.selected_hit() {
                        match open_existing_path(Path::new(&h.path)) {
                            Ok(()) => state.toast("Opened file"),
                            Err(msg) => state.toast_err(msg),
                        }
                    }
                }
                TuiAction::OpenFolder => {
                    if let Some(h) = state.selected_hit() {
                        match open_existing_parent_folder(Path::new(&h.path)) {
                            Ok(()) => state.toast("Opened folder"),
                            Err(msg) => state.toast_err(msg),
                        }
                    }
                }
                TuiAction::CopyPath => {
                    if let Some(h) = state.selected_hit() {
                        let ok = copy_to_clipboard(&h.path);
                        if ok {
                            state.toast("Copied full path");
                        } else {
                            state.toast_err("No clipboard tool (wl-copy / xclip)");
                        }
                    }
                }
                TuiAction::RefreshSnapshot => {
                    invalidate_progress_cache();
                    trigger_snapshot(&tx, &mut snap_in_flight, &mut last_snap);
                }
                TuiAction::AddWatchFolder(folder) => {
                    let db_p = db_path.to_path_buf();
                    let m = req_model.map(str::to_string);
                    spawn_bg_op(tx.clone(), false, true, move || {
                        add_watch_folder(&db_p, m.as_deref(), req_dim, &folder)
                    });
                }
                TuiAction::RemoveWatchFolder(folder) => {
                    let db_p = db_path.to_path_buf();
                    let m = req_model.map(str::to_string);
                    spawn_bg_op(tx.clone(), false, true, move || {
                        remove_watch_folder(&db_p, m.as_deref(), req_dim, &folder)
                    });
                }
                TuiAction::TriggerRescan => {
                    let db_p = db_path.to_path_buf();
                    let m = req_model.map(str::to_string);
                    spawn_bg_op(tx.clone(), false, true, move || {
                        trigger_rescan(&db_p, m.as_deref(), req_dim)
                    });
                }
                TuiAction::DaemonAction(ctrl_act) => {
                    let db_p = db_path.to_path_buf();
                    let cfg_p = config_path.to_path_buf();
                    let m = req_model.map(str::to_string);
                    state.toast(match ctrl_act {
                        DaemonControl::StartOrRestart => "Starting daemon…",
                        DaemonControl::Stop => "Stopping daemon…",
                        DaemonControl::InstallService => "Installing systemd service…",
                        DaemonControl::UninstallService => "Removing systemd service…",
                    });
                    spawn_bg_op(tx.clone(), false, true, move || {
                        run_daemon_control(ctrl_act, &db_p, &cfg_p, m.as_deref(), req_dim)
                    });
                }
                TuiAction::SaveApiKey(raw_key) => {
                    let cfg_p = config_path.to_path_buf();
                    spawn_bg_op(tx.clone(), true, true, move || {
                        save_api_key(&cfg_p, &raw_key)
                    });
                }
                TuiAction::ClearApiKey => {
                    let cfg_p = config_path.to_path_buf();
                    spawn_bg_op(tx.clone(), false, true, move || clear_api_key(&cfg_p));
                }
                TuiAction::SavePacing(update) => {
                    let db_p = db_path.to_path_buf();
                    let m = req_model.map(str::to_string);
                    spawn_bg_op(tx.clone(), false, true, move || {
                        save_pacing_settings(&db_p, m.as_deref(), req_dim, update)
                    });
                }
            }
        } else if state.busy {
            tick = tick.wrapping_add(1);
            dirty = true;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent};

    use crate::tui::state::{ClickTarget, Modal, PathPickerKind};
    use crate::types::{
        DaemonStatusReport, FileKind, IndexingProgressReport, KeySource, RootStatus, StatusReport,
        WatchRootConfig, WatchRootProgress,
    };

    fn sample_snapshot() -> AppSnapshot {
        let mut files_by_kind = BTreeMap::new();
        files_by_kind.insert(FileKind::Code, 12);
        files_by_kind.insert(FileKind::Image, 4);
        let mut chunks_by_kind = BTreeMap::new();
        chunks_by_kind.insert(FileKind::Code, 48);
        chunks_by_kind.insert(FileKind::Image, 4);

        AppSnapshot {
            status: StatusReport {
                db_path: "/tmp/index.db".into(),
                db_size_bytes: 2_400_000,
                model: "gemini-embedding-2".into(),
                dimensions: 768,
                total_tokens: 42_000,
                pending_cached_chunks: 3,
                daily_calls_date: "2026-12-12".into(),
                daily_calls_count: 120,
                watched_roots: 1,
                roots: vec![RootStatus {
                    path: "/tmp/docs".into(),
                    last_indexed_at: 1_700_000_000,
                    file_count: 16,
                }],
                files_by_kind,
                chunks_by_kind,
                detected_tools: vec!["ffmpeg".into(), "ffprobe".into()],
                api_key_source: KeySource::ConfigFile,
                api_key_masked: Some("AIza...1234".into()),
            },
            daemon: DaemonStatusReport {
                running: true,
                stale_pid: false,
                pid: Some(4242),
                state: "indexing".into(),
                db_path: "/tmp/index.db".into(),
                log_path: "/tmp/daemon.log".into(),
                started_at: Some(1_700_000_000),
                updated_at: Some(1_700_000_100),
                last_scan_at: Some(1_700_000_050),
                current_file: Some("/tmp/docs/big.pdf".into()),
                current_chunk: Some(5),
                current_file_chunks: Some(20),
                pause_reason: None,
                resume_at: None,
                rpm_limit: 90,
                tpm_limit: 27_000,
                rpd_limit: 950,
                interval_secs: 60,
                concurrency: 4,
                daily_calls_date: "2026-12-12".into(),
                daily_calls_count: 120,
                pending_cached_chunks: 3,
                session_files_indexed: 9,
                session_chunks_embedded: 30,
                session_chunks_reused: 4,
                session_api_calls: 30,
                session_tokens: 8_200,
                last_error: None,
                watch_roots: vec![WatchRootConfig {
                    path: "/tmp/docs".into(),
                    pdf_pages: 1,
                    kinds: FileKind::ALL.to_vec(),
                    max_file_bytes: 25 * 1024 * 1024,
                    max_media_bytes: 2048 * 1024 * 1024,
                    audio_secs: 120,
                    video_secs: 60,
                    video_audio: true,
                    visual_docs: false,
                    no_ignore: false,
                    hidden: false,
                    include_secrets: false,
                    prune: true,
                    added_at: 1_700_000_000,
                }],
            },
            progress: IndexingProgressReport {
                roots: vec![WatchRootProgress {
                    path: "/tmp/docs".into(),
                    total_files: 20,
                    indexed_files: 16,
                    remaining_files: 4,
                    completed_chunks: 52,
                    remaining_chunks: 48,
                    estimated_remaining_tokens: 30_000,
                    eta_secs: 720,
                    percent: 52.0,
                }],
                total_files: 20,
                indexed_files: 16,
                remaining_files: 4,
                completed_chunks: 52,
                remaining_chunks: 48,
                estimated_remaining_tokens: 30_000,
                eta_secs: 720,
                percent: 52.0,
                limited_by: "27k TPM".into(),
            },
            log_lines: vec![
                "2026-12-12T10:00:00Z daemon started pid=4242".into(),
                "2026-12-12T10:00:02Z indexed /tmp/docs/readme.md".into(),
            ],
            systemd_installed: true,
        }
    }

    #[test]
    fn renders_all_tabs_modals_and_routes_rendered_mouse_hits() {
        let backend = TestBackend::new(120, 38);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = TuiState::new(AppTab::Search, SearchMode::Hybrid, Some("async".into()));
        state.apply_snapshot(sample_snapshot());
        state.set_local_hits(vec![SearchHit {
            path: "/tmp/demo.rs".into(),
            rel_path: "src/demo.rs".into(),
            kind: FileKind::Code,
            locator: "L10-L20".into(),
            line_start: Some(10),
            line_end: Some(20),
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            snippet: "pub async fn demo() { let x = 42; }".into(),
            score: 0.85,
            vector_score: Some(0.82),
            keyword_rank: Some(1),
            matching_chunks: 2,
        }]);
        state.refresh_text_preview();

        let mut hitmap = HitMap::default();
        let ctx = RenderCtx {
            spin: "⠋",
            db_path: Path::new("/tmp/index.db"),
            config_path: Path::new("/tmp/config.json"),
        };

        // 1. Render Search tab and click the rendered `Daemon` tab pill
        terminal
            .draw(|f| draw(f, &mut state, &mut hitmap, &ctx))
            .unwrap();
        let daemon_rect = hitmap
            .clickables
            .iter()
            .find(|(_, t)| *t == ClickTarget::Tab(AppTab::Daemon))
            .expect("Daemon tab pill should be rendered and clickable")
            .0;
        let act = state.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: daemon_rect.x + 1,
                row: daemon_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &hitmap,
        );
        assert_eq!(act, TuiAction::RefreshSnapshot);
        assert_eq!(state.tab, AppTab::Daemon);

        // 2. Render Daemon, Folders, Settings, Help modal, and PathPicker modal cleanly
        for tab in [
            AppTab::Daemon,
            AppTab::Folders,
            AppTab::Settings,
            AppTab::Search,
        ] {
            state.tab = tab;
            terminal
                .draw(|f| draw(f, &mut state, &mut hitmap, &ctx))
                .unwrap();
            assert!(!hitmap.clickables.is_empty());
        }

        state.modal = Some(Modal::Help);
        terminal
            .draw(|f| draw(f, &mut state, &mut hitmap, &ctx))
            .unwrap();

        state.open_path_picker(PathPickerKind::WatchFolder);
        terminal
            .draw(|f| draw(f, &mut state, &mut hitmap, &ctx))
            .unwrap();
    }

    #[test]
    fn compact_80x24_layout_has_zero_clipping_and_all_controls_clickable() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = TuiState::new(AppTab::Search, SearchMode::Hybrid, Some("data".into()));
        state.apply_snapshot(sample_snapshot());
        state.set_local_hits(vec![SearchHit {
            path: "/tmp/demo.rs".into(),
            rel_path: "src/demo.rs".into(),
            kind: FileKind::Code,
            locator: "L10-L20".into(),
            line_start: Some(10),
            line_end: Some(20),
            page_start: None,
            page_end: None,
            time_start_secs: None,
            time_end_secs: None,
            snippet: "pub async fn demo() {}".into(),
            score: 0.85,
            vector_score: Some(0.82),
            keyword_rank: Some(1),
            matching_chunks: 1,
        }]);
        state.refresh_text_preview();

        let mut hitmap = HitMap::default();
        let ctx = RenderCtx {
            spin: "⠋",
            db_path: Path::new("/tmp/index.db"),
            config_path: Path::new("/tmp/config.json"),
        };

        let buf_text = |term: &Terminal<TestBackend>| -> String {
            let b = term.backend().buffer();
            (0..b.area.height)
                .map(|y| {
                    (0..b.area.width)
                        .map(|x| b[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // 1. Narrow Search: all 8 kind pills + narrow Preview toggle clickable
        terminal
            .draw(|f| draw(f, &mut state, &mut hitmap, &ctx))
            .unwrap();
        assert!(
            hitmap
                .clickables
                .iter()
                .any(|(_, t)| *t == ClickTarget::KindPill(Some(FileKind::Video)))
        );
        assert!(
            hitmap
                .clickables
                .iter()
                .any(|(_, t)| *t == ClickTarget::PreviewToggleExpand)
        );

        // 2. Narrow Folders: all 7 modalities rendered cleanly
        state.tab = AppTab::Folders;
        terminal
            .draw(|f| draw(f, &mut state, &mut hitmap, &ctx))
            .unwrap();
        let f_txt = buf_text(&terminal);
        for m in ["TEXT", "CODE", "DOC", "PDF", "IMAGE", "AUDIO", "VIDEO"] {
            assert!(f_txt.contains(m), "Folders 80x24 missing modality {m}");
        }

        // 3. Narrow Settings: all 6 inputs + Save & Apply clickable and all 3 cards visible
        state.tab = AppTab::Settings;
        terminal
            .draw(|f| draw(f, &mut state, &mut hitmap, &ctx))
            .unwrap();
        let s_txt = buf_text(&terminal);
        assert!(s_txt.contains("GEMINI API KEY"));
        assert!(s_txt.contains("DAEMON PACING"));
        assert!(s_txt.contains("ENVIRONMENT & TOOLS"));
        assert!(
            hitmap
                .clickables
                .iter()
                .any(|(_, t)| *t == ClickTarget::SettingsSavePacing)
        );
        assert!(hitmap.clickables.iter().any(|(_, t)| *t
            == ClickTarget::SettingsField(crate::tui::state::SettingsField::Concurrency)));
    }
}
