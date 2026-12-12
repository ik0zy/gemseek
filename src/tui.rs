//! Terminal command-bar UI (`gemseek tui`).
//!
//! Typing runs an offline keyword search (no API call). `Enter` runs one semantic search for the
//! current query; pressing `Enter` again opens the selected file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::chunker::text::decode_text_bytes;
use crate::config::resolve_api_key;
use crate::daemon::daemon_status;
use crate::db::Db;
use crate::desktop::{
    copy_to_clipboard, kind_filter_label, mode_label, next_kind_filter, next_mode, open_parent_folder,
    open_path, score_label,
};
use crate::error::Result;
use crate::gemini::GeminiClient;
use crate::search::{SearchOptions, run_search, search_with_vector};
use crate::types::{FileKind, SearchHit, SearchMode};

const CANVAS: Color = Color::Rgb(0x11, 0x12, 0x14);
const SELECTED_BG: Color = Color::Rgb(0x23, 0x27, 0x30);
const BORDER: Color = Color::Rgb(0x26, 0x29, 0x30);
const TEXT: Color = Color::Rgb(0xEC, 0xEE, 0xF2);
const TEXT_2: Color = Color::Rgb(0x96, 0x9D, 0xA8);
const MUTED: Color = Color::Rgb(0x65, 0x6C, 0x78);
const ACCENT: Color = Color::Rgb(0xE2, 0xA8, 0x57);

const RESULT_LIMIT: usize = 40;
const TOAST_SECS: u64 = 3;
const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

/// What the runner should do after a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    RunLocal,
    RunSemantic,
    OpenSelected,
    OpenFolder,
    CopyPath,
    Quit,
}

/// Pure UI state, kept free of I/O so the key handling can be unit tested.
pub struct TuiState {
    pub query: String,
    pub cursor: usize,
    pub mode: SearchMode,
    pub kind: Option<FileKind>,
    pub hits: Vec<SearchHit>,
    pub selected: usize,
    pub busy: bool,
    pub preview: String,
    preview_for: Option<(String, Option<usize>)>,
    semantic_key: Option<String>,
    toast: Option<(String, Instant)>,
}

impl TuiState {
    pub fn new(mode: SearchMode, query: Option<String>) -> Self {
        let query = query.unwrap_or_default();
        let cursor = query.chars().count();
        Self {
            query,
            cursor,
            mode,
            kind: None,
            hits: Vec::new(),
            selected: 0,
            busy: false,
            preview: String::new(),
            preview_for: None,
            semantic_key: None,
            toast: None,
        }
    }

    fn semantic_key_now(&self) -> String {
        format!("{}\u{1}{}\u{1}{}", self.query, self.mode, kind_filter_label(self.kind))
    }

    pub fn selected_hit(&self) -> Option<&SearchHit> {
        self.hits.get(self.selected)
    }

    pub fn set_local_hits(&mut self, hits: Vec<SearchHit>) {
        self.hits = hits;
        self.selected = 0;
    }

    pub fn set_semantic_hits(&mut self, hits: Vec<SearchHit>, key: String) {
        self.hits = hits;
        self.selected = 0;
        self.semantic_key = Some(key);
    }

    pub fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    pub fn active_toast(&self) -> Option<&str> {
        self.toast
            .as_ref()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(TOAST_SECS))
            .map(|(m, _)| m.as_str())
    }

    fn byte_idx(&self, char_idx: usize) -> usize {
        self.query
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.query.len())
    }

    fn move_selection(&mut self, delta: isize) {
        if self.hits.is_empty() {
            self.selected = 0;
            return;
        }
        let max = self.hits.len() - 1;
        let next = self.selected as isize + delta;
        self.selected = next.clamp(0, max as isize) as usize;
    }

    fn delete_word_back(&mut self) {
        let chars: Vec<char> = self.query.chars().collect();
        let mut i = self.cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        let rebuilt: String = chars[..i].iter().chain(chars[self.cursor..].iter()).collect();
        self.query = rebuilt;
        self.cursor = i;
    }

    /// Applies a key press and tells the runner what to do next.
    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => Action::Quit,
            KeyCode::Char('c') if ctrl => Action::Quit,
            KeyCode::Char('u') | KeyCode::Char('l') if ctrl => {
                self.query.clear();
                self.cursor = 0;
                Action::RunLocal
            }
            KeyCode::Char('w') if ctrl => {
                self.delete_word_back();
                Action::RunLocal
            }
            KeyCode::Char('t') if ctrl => {
                self.mode = next_mode(self.mode);
                Action::RunLocal
            }
            KeyCode::Char('o') if ctrl => Action::OpenFolder,
            KeyCode::Char('y') if ctrl => Action::CopyPath,
            KeyCode::Char('n') if ctrl => {
                self.move_selection(1);
                Action::None
            }
            KeyCode::Char('p') if ctrl => {
                self.move_selection(-1);
                Action::None
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                let b = self.byte_idx(self.cursor);
                self.query.insert(b, c);
                self.cursor += 1;
                Action::RunLocal
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let b = self.byte_idx(self.cursor - 1);
                    self.query.remove(b);
                    self.cursor -= 1;
                }
                Action::RunLocal
            }
            KeyCode::Delete => {
                if self.cursor < self.query.chars().count() {
                    let b = self.byte_idx(self.cursor);
                    self.query.remove(b);
                }
                Action::RunLocal
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                Action::None
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.query.chars().count());
                Action::None
            }
            KeyCode::Home => {
                self.cursor = 0;
                Action::None
            }
            KeyCode::End => {
                self.cursor = self.query.chars().count();
                Action::None
            }
            KeyCode::Up => {
                self.move_selection(-1);
                Action::None
            }
            KeyCode::Down => {
                self.move_selection(1);
                Action::None
            }
            KeyCode::Tab => {
                self.kind = next_kind_filter(self.kind, true);
                Action::RunLocal
            }
            KeyCode::BackTab => {
                self.kind = next_kind_filter(self.kind, false);
                Action::RunLocal
            }
            KeyCode::Enter => {
                let wants_semantic = self.mode != SearchMode::Keyword
                    && !self.query.trim().is_empty()
                    && self.semantic_key.as_deref() != Some(self.semantic_key_now().as_str());
                if wants_semantic {
                    Action::RunSemantic
                } else if !self.hits.is_empty() {
                    Action::OpenSelected
                } else {
                    Action::None
                }
            }
            _ => Action::None,
        }
    }

    /// Recomputes the preview text only when the selected result changed.
    pub fn refresh_preview(&mut self) {
        let want = self
            .selected_hit()
            .map(|h| (h.path.clone(), h.line_start));
        if want == self.preview_for {
            return;
        }
        self.preview = self.selected_hit().map(build_preview).unwrap_or_default();
        self.preview_for = want;
    }
}

fn build_preview(hit: &SearchHit) -> String {
    if matches!(hit.kind, FileKind::Text | FileKind::Code)
        && let Some(start) = hit.line_start
        && let Ok(meta) = fs::metadata(&hit.path)
        && meta.len() <= 512 * 1024
        && let Ok(bytes) = fs::read(&hit.path)
        && let Some(text) = decode_text_bytes(&bytes)
    {
        let lines: Vec<&str> = text.lines().skip(start.saturating_sub(1)).take(40).collect();
        if !lines.is_empty() {
            return lines.join("\n");
        }
    }
    hit.snippet.clone()
}

struct SemanticResult {
    seq: u64,
    key: String,
    result: std::result::Result<Vec<SearchHit>, String>,
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            prev(info);
        }));
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

fn base_options(state: &TuiState, mode: SearchMode, query: &str) -> SearchOptions {
    SearchOptions {
        query: Some(query.to_string()),
        image_path: None,
        audio_path: None,
        video_path: None,
        mode,
        kinds: state.kind.into_iter().collect(),
        path_prefix: None,
        exts: Vec::new(),
        limit: RESULT_LIMIT,
        chunks: false,
        min_score: None,
    }
}

fn local_hits(db: &Db, state: &TuiState) -> Vec<SearchHit> {
    let q = state.query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let opts = base_options(state, SearchMode::Keyword, q);
    search_with_vector(db, None, Some(q), SearchMode::Keyword, &opts).unwrap_or_default()
}

fn daemon_line(db_path: &Path) -> String {
    match daemon_status(db_path, None, None) {
        Ok(r) => {
            let state = if r.running { r.state } else { "stopped".to_string() };
            format!(
                "daemon {state} · {}/{} RPD · {} pending",
                r.daily_calls_count, r.rpd_limit, r.pending_cached_chunks
            )
        }
        Err(_) => "daemon unavailable".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_semantic(
    tx: Sender<SemanticResult>,
    seq: u64,
    key: String,
    db_path: PathBuf,
    req_model: Option<String>,
    req_dim: Option<usize>,
    client: GeminiClient,
    opts: SearchOptions,
) {
    std::thread::spawn(move || {
        let result = (|| -> std::result::Result<Vec<SearchHit>, String> {
            let db = Db::open_existing(&db_path, req_model.as_deref(), req_dim)
                .map_err(|e| e.to_string())?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(run_search(&db, Some(&client), &opts))
                .map_err(|e| e.to_string())
        })();
        let _ = tx.send(SemanticResult { seq, key, result });
    });
}

/// Runs the interactive terminal UI until the user quits.
pub fn run_tui(
    db_path: &Path,
    config_path: &Path,
    flag_api_key: Option<&str>,
    req_model: Option<&str>,
    req_dim: Option<usize>,
    initial_query: Option<String>,
    mode: SearchMode,
) -> Result<()> {
    let db = Db::open_existing(db_path, req_model, req_dim)?;
    let client = resolve_api_key(flag_api_key, config_path)
        .0
        .and_then(|k| GeminiClient::new(k, db.model().to_string(), db.dimensions()).ok());

    let mut state = TuiState::new(mode, initial_query);
    if !state.query.trim().is_empty() {
        let hits = local_hits(&db, &state);
        state.set_local_hits(hits);
    }

    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    let (tx, rx) = mpsc::channel::<SemanticResult>();
    let mut seq = 0u64;
    let mut tick = 0usize;
    let mut dirty = true;
    let mut daemon_text = daemon_line(db_path);
    let mut daemon_checked = Instant::now();

    loop {
        while let Ok(res) = rx.try_recv() {
            if res.seq == seq {
                state.busy = false;
                match res.result {
                    Ok(hits) => state.set_semantic_hits(hits, res.key),
                    Err(e) => state.toast(e),
                }
                dirty = true;
            }
        }
        if daemon_checked.elapsed() > Duration::from_secs(5) {
            daemon_text = daemon_line(db_path);
            daemon_checked = Instant::now();
            dirty = true;
        }
        if state.toast.is_some() {
            dirty = true;
        }
        if dirty {
            state.refresh_preview();
            let spin = SPINNER[tick % SPINNER.len()];
            terminal.draw(|f| draw(f, &state, &daemon_text, spin))?;
            dirty = false;
        }

        let timeout = if state.busy {
            Duration::from_millis(90)
        } else if state.toast.is_some() {
            Duration::from_millis(500)
        } else {
            Duration::from_millis(1000)
        };

        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    dirty = true;
                    match state.handle_key(key) {
                        Action::None => {}
                        Action::Quit => break,
                        Action::RunLocal => {
                            seq += 1;
                            state.busy = false;
                            let hits = local_hits(&db, &state);
                            state.set_local_hits(hits);
                        }
                        Action::RunSemantic => match &client {
                            None => state.toast("No API key. Run: gemseek auth set"),
                            Some(c) => {
                                seq += 1;
                                state.busy = true;
                                let q = state.query.trim().to_string();
                                let opts = base_options(&state, state.mode, &q);
                                spawn_semantic(
                                    tx.clone(),
                                    seq,
                                    state.semantic_key_now(),
                                    db_path.to_path_buf(),
                                    req_model.map(str::to_string),
                                    req_dim,
                                    c.clone(),
                                    opts,
                                );
                            }
                        },
                        Action::OpenSelected => {
                            if let Some(h) = state.selected_hit() {
                                let ok = open_path(Path::new(&h.path));
                                let msg = if ok { "Opened file" } else { "xdg-open failed" };
                                state.toast(msg);
                            }
                        }
                        Action::OpenFolder => {
                            if let Some(h) = state.selected_hit() {
                                let ok = open_parent_folder(Path::new(&h.path));
                                let msg = if ok { "Opened folder" } else { "xdg-open failed" };
                                state.toast(msg);
                            }
                        }
                        Action::CopyPath => {
                            if let Some(h) = state.selected_hit() {
                                let ok = copy_to_clipboard(&h.path);
                                let msg = if ok {
                                    "Path copied"
                                } else {
                                    "No clipboard tool (wl-copy / xclip)"
                                };
                                state.toast(msg);
                            }
                        }
                    }
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        } else if state.busy {
            tick += 1;
            dirty = true;
        }
    }

    Ok(())
}

fn draw(frame: &mut Frame, state: &TuiState, daemon_text: &str, spin: &str) {
    let area = frame.area();
    frame.render_widget(Block::default().style(Style::default().bg(CANVAS)), area);
    let rows = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(3),
        Constraint::Length(3),
    ])
    .split(area);
    draw_header(frame, rows[0], state, spin);
    draw_body(frame, rows[1], state);
    draw_footer(frame, rows[2], state, daemon_text);
}

fn hairline(width: u16) -> Paragraph<'static> {
    Paragraph::new("─".repeat(width as usize)).style(Style::default().fg(BORDER).bg(CANVAS))
}

fn draw_header(frame: &mut Frame, area: Rect, state: &TuiState, spin: &str) {
    let prompt_area = Rect { height: 1, ..area };
    let rule_area = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };

    let prefix = " ❯  ";
    let line = if state.query.is_empty() {
        Line::from(vec![
            Span::styled(prefix, Style::default().fg(ACCENT)),
            Span::styled(
                "Search files, lyrics, quotes, concepts…",
                Style::default().fg(MUTED),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(prefix, Style::default().fg(ACCENT)),
            Span::styled(state.query.clone(), Style::default().fg(TEXT)),
        ])
    };
    frame.render_widget(Paragraph::new(line), prompt_area);

    let mut badges = Vec::new();
    if state.busy {
        badges.push(Span::styled(format!("{spin} searching   "), Style::default().fg(ACCENT)));
    }
    badges.push(Span::styled(
        mode_label(state.mode),
        Style::default().fg(TEXT_2).add_modifier(Modifier::BOLD),
    ));
    badges.push(Span::styled("  ·  ", Style::default().fg(MUTED)));
    badges.push(Span::styled(
        kind_filter_label(state.kind),
        Style::default().fg(TEXT_2).add_modifier(Modifier::BOLD),
    ));
    badges.push(Span::raw("  "));
    frame.render_widget(
        Paragraph::new(Line::from(badges)).alignment(Alignment::Right),
        prompt_area,
    );
    frame.render_widget(hairline(area.width), rule_area);

    let before: String = state.query.chars().take(state.cursor).collect();
    let x = prompt_area.x + Line::from(prefix).width() as u16 + Line::from(before).width() as u16;
    frame.set_cursor_position((x.min(area.right().saturating_sub(1)), prompt_area.y));
}

fn draw_body(frame: &mut Frame, area: Rect, state: &TuiState) {
    if area.width >= 90 {
        let cols = Layout::horizontal([Constraint::Percentage(46), Constraint::Min(30)]).split(area);
        draw_results(frame, cols[0], state);
        draw_preview(frame, cols[1], state);
    } else {
        draw_results(frame, area, state);
    }
}

fn draw_results(frame: &mut Frame, area: Rect, state: &TuiState) {
    if state.hits.is_empty() {
        let msg = if state.query.trim().is_empty() {
            "Type to search offline. Enter runs a semantic search."
        } else if state.mode == SearchMode::Keyword {
            "No matches."
        } else if state.busy {
            ""
        } else {
            "No offline matches. Press Enter for a semantic search."
        };
        let p = Paragraph::new(Line::from(Span::styled(msg, Style::default().fg(MUTED))))
            .alignment(Alignment::Left);
        frame.render_widget(p, area.inner(Margin::new(3, 1)));
        return;
    }

    let visible = (area.height as usize / 2).max(1);
    let start = if state.selected >= visible {
        state.selected + 1 - visible
    } else {
        0
    };

    let mut lines: Vec<Line> = Vec::new();
    for (i, hit) in state.hits.iter().enumerate().skip(start).take(visible) {
        let selected = i == state.selected;
        let bg = if selected { SELECTED_BG } else { CANVAS };
        let marker = if selected { "▎" } else { " " };
        let name_style = if selected {
            Style::default().fg(TEXT).bg(bg).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT).bg(bg)
        };
        lines.push(
            Line::from(vec![
                Span::styled(marker, Style::default().fg(ACCENT).bg(bg)),
                Span::styled(
                    format!(" {:<5} ", hit.kind.as_str().to_uppercase()),
                    Style::default().fg(MUTED).bg(bg),
                ),
                Span::styled(hit.rel_path.clone(), name_style),
            ])
            .style(Style::default().bg(bg)),
        );
        let mut meta = format!("{}   {}", hit.locator, score_label(hit));
        if hit.matching_chunks > 1 {
            meta.push_str(&format!(" · {} chunks", hit.matching_chunks));
        }
        lines.push(
            Line::from(vec![
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(format!("         {meta}"), Style::default().fg(MUTED).bg(bg)),
            ])
            .style(Style::default().bg(bg)),
        );
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_preview(frame: &mut Frame, area: Rect, state: &TuiState) {
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(BORDER));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner = inner.inner(Margin::new(2, 0));

    let Some(hit) = state.selected_hit() else {
        return;
    };

    let mut lines = vec![
        Line::from(Span::styled(
            hit.rel_path.clone(),
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(hit.path.clone(), Style::default().fg(MUTED))),
        Line::from(Span::styled(
            format!(
                "{} · {} · {}",
                hit.kind.as_str().to_uppercase(),
                hit.locator,
                score_label(hit)
            ),
            Style::default().fg(TEXT_2),
        )),
        Line::from(""),
    ];
    for l in state.preview.lines() {
        lines.push(Line::from(Span::styled(l.to_string(), Style::default().fg(TEXT_2))));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn draw_footer(frame: &mut Frame, area: Rect, state: &TuiState, daemon_text: &str) {
    let rule = Rect { height: 1, ..area };
    let hints = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    let status = Rect {
        y: area.y + 2,
        height: 1,
        ..area
    };
    frame.render_widget(hairline(area.width), rule);

    let key = |k: &'static str| Span::styled(k, Style::default().fg(TEXT));
    let label = |l: &'static str| Span::styled(l, Style::default().fg(MUTED));
    let hint_line = Line::from(vec![
        Span::raw(" "),
        key("↵"),
        label(" search/open   "),
        key("↑↓"),
        label(" move   "),
        key("tab"),
        label(" kind   "),
        key("^T"),
        label(" mode   "),
        key("^O"),
        label(" folder   "),
        key("^Y"),
        label(" copy   "),
        key("esc"),
        label(" quit"),
    ]);
    frame.render_widget(Paragraph::new(hint_line), hints);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {daemon_text}"),
            Style::default().fg(MUTED),
        ))),
        status,
    );
    if let Some(msg) = state.active_toast() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("{msg} "),
                Style::default().fg(ACCENT),
            )))
            .alignment(Alignment::Right),
            status,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(state: &mut TuiState, code: KeyCode) -> Action {
        state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(state: &mut TuiState, c: char) -> Action {
        state.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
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
            snippet: format!("snippet {name}"),
            score: 0.1,
            vector_score: None,
            keyword_rank: Some(1),
            matching_chunks: 1,
        }
    }

    #[test]
    fn typing_edits_utf8_safely_and_requests_local_search() {
        let mut s = TuiState::new(SearchMode::Hybrid, None);
        assert_eq!(press(&mut s, KeyCode::Char('c')), Action::RunLocal);
        press(&mut s, KeyCode::Char('é'));
        press(&mut s, KeyCode::Char('x'));
        assert_eq!(s.query, "céx");
        press(&mut s, KeyCode::Left);
        press(&mut s, KeyCode::Backspace);
        assert_eq!(s.query, "cx");
        assert_eq!(s.cursor, 1);
        press(&mut s, KeyCode::Delete);
        assert_eq!(s.query, "c");
        ctrl(&mut s, 'u');
        assert!(s.query.is_empty());
        assert_eq!(s.cursor, 0);
    }

    #[test]
    fn ctrl_w_deletes_previous_word() {
        let mut s = TuiState::new(SearchMode::Hybrid, Some("alpha beta gamma".into()));
        ctrl(&mut s, 'w');
        assert_eq!(s.query, "alpha beta ");
        ctrl(&mut s, 'w');
        assert_eq!(s.query, "alpha ");
    }

    #[test]
    fn enter_runs_one_semantic_search_then_opens() {
        let mut s = TuiState::new(SearchMode::Hybrid, Some("sourdough".into()));
        s.set_local_hits(vec![hit("a.md"), hit("b.md")]);
        assert_eq!(press(&mut s, KeyCode::Enter), Action::RunSemantic);
        let key = s.semantic_key_now();
        s.set_semantic_hits(vec![hit("a.md")], key);
        assert_eq!(press(&mut s, KeyCode::Enter), Action::OpenSelected);

        // Editing the query makes the next Enter search again.
        press(&mut s, KeyCode::Char('s'));
        assert_eq!(press(&mut s, KeyCode::Enter), Action::RunSemantic);
    }

    #[test]
    fn keyword_mode_and_empty_query_never_call_the_api() {
        let mut s = TuiState::new(SearchMode::Keyword, Some("needle".into()));
        s.set_local_hits(vec![hit("a.md")]);
        assert_eq!(press(&mut s, KeyCode::Enter), Action::OpenSelected);

        let mut empty = TuiState::new(SearchMode::Hybrid, None);
        assert_eq!(press(&mut empty, KeyCode::Enter), Action::None);
    }

    #[test]
    fn tab_cycles_kind_and_ctrl_t_cycles_mode() {
        let mut s = TuiState::new(SearchMode::Hybrid, None);
        assert_eq!(press(&mut s, KeyCode::Tab), Action::RunLocal);
        assert_eq!(s.kind, Some(FileKind::Text));
        press(&mut s, KeyCode::BackTab);
        assert_eq!(s.kind, None);
        assert_eq!(ctrl(&mut s, 't'), Action::RunLocal);
        assert_eq!(s.mode, SearchMode::Vector);
        ctrl(&mut s, 't');
        ctrl(&mut s, 't');
        assert_eq!(s.mode, SearchMode::Hybrid);
    }

    #[test]
    fn selection_is_clamped_and_esc_quits() {
        let mut s = TuiState::new(SearchMode::Hybrid, None);
        press(&mut s, KeyCode::Down);
        assert_eq!(s.selected, 0);
        s.set_local_hits(vec![hit("a"), hit("b")]);
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Down);
        assert_eq!(s.selected, 1);
        press(&mut s, KeyCode::Up);
        press(&mut s, KeyCode::Up);
        assert_eq!(s.selected, 0);
        assert_eq!(press(&mut s, KeyCode::Esc), Action::Quit);
    }
}
