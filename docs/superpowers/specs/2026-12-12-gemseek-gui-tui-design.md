# gemseek GUI + TUI design

Date: 2026-12-12

## Intent

`gemseek` is a CLI/daemon. The user wants two more ways to use it, with very low
resource usage and a restrained, well-made look:

1. **Launcher** (`gemseek-gui --launcher`, bound to `Alt+Space`): a Raycast-style
   command bar. Open, type, pick, Enter, gone.
2. **Full app** (`gemseek-gui`, opened from the GNOME app icon): fullscreen-capable
   window for search, folders, daemon/usage and settings (API key included).
3. **TUI** (`gemseek tui`): the same command-bar flow inside a terminal.

## Goals

- Zero idle cost: the launcher is an ephemeral process (nothing resident). The full app
  only polls while the Daemon tab is visible.
- One shared backend: everything goes through the existing `gemseek` library crate
  (`db`, `search`, `daemon`, `config`). No second index, no IPC server.
- Quota-safe search: typing runs offline FTS5 (no API call). `Enter` runs one
  Gemini hybrid/vector search for the current query. `Enter` again opens the file.

## Non-goals / anti-goals

- No webview, no Electron/Tauri, no resident tray process.
- No gradients, emoji, glow, card shadows or decorative chrome.
- No new storage format; the SQLite index stays untouched.

## Approaches considered

| Approach | Trade-off | Decision |
|----------|-----------|----------|
| GPUI (Zed's UI crate, on crates.io 0.3) | Native Wayland/Vulkan, event-driven, stable versioned release | **Chosen** |
| Rune (anomalyco) | Interesting, but pre-release and git-pinned only | Rejected |
| Resident launcher with socket toggle | ~40-55 MB always resident, Wayland focus issues | Rejected |
| Ephemeral launcher process | 0 MB when closed, ~100 ms start | **Chosen** |
| TUI inside `gemseek` binary (ratatui) | No GPU deps in the CLI binary | **Chosen** |

## Layout

Cargo workspace. Root crate `gemseek` (CLI + library + `tui` module). Member crate
`crates/gemseek-gui` (GPUI). `default-members = ["."]` so plain `cargo build` stays
free of GUI dependencies.

## Visual system ("obsidian")

| Token | Value |
|-------|-------|
| canvas | `#111214` |
| surface | `#17191D` |
| selected row | `#232730` |
| hairline | `#262930` |
| text primary / secondary / muted | `#ECEEF2` / `#969DA8` / `#656C78` |
| accent (single) | `#E2A857` |
| ok / warn / err | `#4EA86A` / `#D99B43` / `#D15B5B` |

Rules: 1 px hairlines instead of boxes, 2 px accent bar for the selected row,
uppercase monospace kind tags, tight spacing, text does the work.

## Behaviour

- Launcher: 780x500 window, query input, result list + preview, footer with key hints.
  Keys: `Enter` search/open, `Up/Down` move, `Tab` cycle kind, `Ctrl+M` cycle mode,
  `Ctrl+O` open folder, `Ctrl+Y` copy path, `Ctrl+,` open full app, `Esc` close.
- Full app: sidebar (Search, Folders, Daemon, Settings), `F11` fullscreen.
  Settings: API key (masked entry, saved 0600), quota pacing, detected tools.
- TUI: same layout and keys, rendered with ratatui.

## Integration

- `assets/gemseek.desktop` + `assets/gemseek.svg` installed to the user's XDG dirs.
- GNOME custom keybinding `<Alt>space` -> `gemseek-gui --launcher` (GNOME's default
  `activate-window-menu` binding on Alt+Space is cleared).

## Left to the builder

Exact pixel metrics, text input details, and the daemon-control wiring are implementation
choices as long as they stay within the rules above.
