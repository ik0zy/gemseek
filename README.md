# gemseek

[![CI](https://github.com/ik0zy/gemseek/actions/workflows/ci.yml/badge.svg)](https://github.com/ik0zy/gemseek/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Lightweight multimodal local file semantic search powered by Google's **Gemini Embedding API** (`gemini-embedding-2`) and local **SQLite** (cosine similarity + FTS5 hybrid search).

No local embedding weights or GPU inference runtime required — all vectors, metadata, and full-text indexes live locally in a single SQLite database (`~/.local/share/gemseek/index.db`).

---

## Features

- **Universal multimodal in one shared vector space:**
  - **Text & rich text (`text`):** `.txt`, `.md`, `.rst`, `.org`, `.tex`, `.json`, `.yaml`, `.toml`, `.csv`, `.tsv`, `.log`, `.ipynb` (Jupyter notebooks), `.srt`/`.vtt`/`.ass` (subtitles), `.lrc` (synced lyrics), `.eml`/`.mhtml` (emails), `.html`, `.xml`, with UTF-8 / UTF-16 / Windows-1252 decoding.
  - **Source code (`code`):** Rust, Python, JS/TS, Go, C/C++, Java, Kotlin, Swift, Zig, Shell, SQL, Nix, Dockerfile, Makefile, and 50+ more.
  - **Office, presentations, spreadsheets & ebooks (`doc`):** `.pptx`, `.pptm`, `.ppsx`, `.potx`, `.ppt`, `.docx`, `.docm`, `.dotx`, `.doc`, `.xlsx`, `.xlsm`, `.xlsb`, `.xls`, `.ods`, `.odt`, `.odp`, `.rtf`, `.epub`, `.fb2`, `.pages`, `.numbers` (pure-Rust extractors built in; optional LibreOffice `soffice` for legacy binary formats and `--visual-docs` slide rendering).
  - **PDFs (`pdf`):** split into configurable 1–6 page chunks with combined text and visual page understanding.
  - **Images (`image`):** `.png`, `.jpg`, `.webp`, `.gif`, `.bmp`, `.tiff`, `.ico`, `.qoi`, `.tga`, `.pnm`, plus `.heic`/`.heif`/`.avif`/`.jxl`/`.svg` (via optional `heif-convert` / `magick` / `ffmpeg`).
  - **Audio (`audio`):** `.mp3`, `.flac`, `.wav`, `.m4a`, `.aac`, `.ogg`, `.opus`, `.wma`, `.aiff`, `.alac`, `.ape`, `.wv`, `.mka`, `.amr`, `.ac3`, `.dts`, `.mid` (chunked via `ffmpeg`/`ffprobe`, default 120s chunks with 5s overlap; embedded lyrics tags and sidecar `.lrc` files indexed into FTS5 at zero extra API cost).
  - **Video (`video`):** `.mkv`, `.mp4`, `.mov`, `.webm`, `.avi`, `.m4v`, `.wmv`, `.flv`, `.mpg`, `.mpeg`, `.m2ts`, `.mts`, `.vob`, `.ogv`, `.3gp`, `.rmvb` (visual clips + separate audio-track embeddings + embedded subtitle FTS5 indexing via `ffmpeg`/`ffprobe`).
- **Quota-aware pacing & resumability:** persists each embedded chunk immediately in SQLite (`pending_embeddings`), parses HTTP 429 `RetryInfo` delays, and defaults to free-tier-safe pacing (`90 RPM`, `27K TPM`, `950 RPD`, reserving 50 requests/day for search).
- **Continuous background daemon + progress ETA:** watch large folders (such as `~/Documents`) over days or weeks — automatically pauses at rate/daily limits, resumes after reset, picks up edits/deletions, and tracks per-folder progress percentage and quota-aware completion ETA.
- **Hybrid + 100% offline search:** merges vector cosine similarity and SQLite FTS5 BM25 via Reciprocal Rank Fusion, plus `--mode keyword` for offline search with zero API calls.
- **Three native interfaces sharing one backend:**
  - **CLI (`gemseek`)** for scripting, daemon control, and shell pipelines.
  - **Terminal Workstation TUI (`gemseek tui`)** — Yazi / Helix-inspired native transparent `ratatui` UI with full mouse support, live syntax/query-highlighted previews, true-color half-block (`▀`) image & video previews, draggable split pane, folder progress bars, and daemon logs.
  - **Desktop App & Quick Launcher (`gemseek-gui`, `gemseek-gui --launcher`)** — lightweight native GPUI app (Wayland/X11) styled for GNOME Libadwaita Dark with a floating Raycast-style command bar (0 MB RAM when closed).

---

## Build & Install

### CLI + TUI (`gemseek`)

```bash
cargo build --release
# Binary: ./target/release/gemseek

# Or install directly:
cargo install --path .
```

### Desktop GUI + Quick Launcher (`gemseek-gui`)

On Linux, install the GPUI system development libraries first:

<details>
<summary>Linux GUI build dependencies (Ubuntu/Debian, Arch, Fedora)</summary>

- **Ubuntu / Debian:**
  ```bash
  sudo apt-get update && sudo apt-get install -y \
    libfontconfig-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libxcb1-dev libx11-xcb-dev libvulkan1
  ```
- **Arch Linux:**
  ```bash
  sudo pacman -S fontconfig wayland libxkbcommon libxkbcommon-x11 libxcb vulkan-icd-loader
  ```
- **Fedora:**
  ```bash
  sudo dnf install fontconfig-devel wayland-devel libxkbcommon-devel \
    libxkbcommon-x11-devel libxcb-devel vulkan-loader
  ```

</details>

```bash
cargo build --release --workspace
install -Dm755 target/release/gemseek ~/.local/bin/gemseek
install -Dm755 target/release/gemseek-gui ~/.local/bin/gemseek-gui
```

Optional runtime tools (detected automatically, inspect with `gemseek status`): `ffmpeg`, `ffprobe` (audio/video indexing & frame previews), `pdftoppm` (high-DPI PDF GUI previews), `soffice` (`--visual-docs` and legacy `.doc`/`.ppt`), `magick` / `heif-convert` (`.heic`/`.avif`/`.svg`).

### Desktop Entry & GNOME Quick Launcher Shortcut

```bash
install -Dm644 assets/gemseek.desktop ~/.local/share/applications/gemseek.desktop
install -Dm644 assets/gemseek.svg ~/.local/share/icons/hicolor/scalable/apps/gemseek.svg
```

Bind `gemseek-gui --launcher` to `Alt+Space` (or your preferred keybinding) in your desktop shortcut settings for an instant floating quick search bar.

### Shell Tab Completion

```bash
# Bash
mkdir -p ~/.local/share/bash-completion/completions
gemseek completions bash > ~/.local/share/bash-completion/completions/gemseek

# Fish
mkdir -p ~/.config/fish/completions
gemseek completions fish > ~/.config/fish/completions/gemseek.fish

# Zsh (ensure ~/.zfunc is in $fpath before compinit)
mkdir -p ~/.zfunc
gemseek completions zsh > ~/.zfunc/_gemseek
```

---

## Authentication

`gemseek` resolves your Gemini API key in this order:
1. `--api-key <KEY>` CLI flag
2. `GEMINI_API_KEY` environment variable
3. `~/.config/gemseek/config.json` (saved atomically with `0600` permissions via `gemseek auth set`)

```bash
export GEMINI_API_KEY="your-key-here"
# or save locally (recommended for the background daemon / systemd service):
gemseek auth set
gemseek auth status
```

---

## Usage

### Preview Cost & Index Files

```bash
gemseek index --dry-run            # estimate chunks, tokens, and paid-tier USD cost
gemseek index                      # index current directory & subfolders (.)
gemseek index --pdf-pages 4        # batch 4 PDF pages per API call (max 6)
gemseek index ./docs --no-images --no-video
gemseek index ./slides --visual-docs
gemseek index ./project --unlimited --json
```

### Continuous Background Daemon

```bash
# Register folders and run detached background daemon
gemseek index --background --pdf-pages 4
gemseek daemon start ~/Documents --pdf-pages 4 --interval 60

# Inspect live folder progress, completion ETA, quota countdown, and logs
gemseek daemon status
gemseek daemon logs -f

# Manage watched folders or stop
gemseek daemon add ~/Projects
gemseek daemon remove ~/Projects
gemseek daemon stop
```

On Linux (`systemd --user`), auto-start the daemon on login (save your API key with `gemseek auth set` first):

```bash
gemseek daemon install-service
gemseek daemon uninstall-service
```

### Search

```bash
# Hybrid (semantic vector + FTS5 keyword)
gemseek search "fermenting sourdough starter"

# Filter by modality (`text`, `code`, `doc`, `pdf`, `image`, `audio`, `video`)
gemseek search "verify bearer token expiration" --kind code
gemseek search "quarterly revenue forecast" --kind doc
gemseek search "ocean floor volcanic vents" --kind pdf -n 5

# Cross-modal search using an image, audio, or video query
gemseek search --image ./query.png --kind image
gemseek search --audio ./sample.flac --kind audio
gemseek search --video ./clip.mkv --kind video
gemseek search "similar diagram with dark background" --image ./sketch.png

# 100% offline keyword search (zero API calls)
gemseek search "verify_jwt_token" --mode keyword

# Include lower-similarity vector matches
gemseek search "broad topic" --min-score 0

# Machine-readable JSON output
gemseek search "database migrations" --json
```

### TUI & Desktop GUI

```bash
gemseek tui                          # full mouse-interactive terminal workstation
gemseek tui --tab daemon             # open directly on Daemon & Usage monitor
gemseek-gui --launcher               # floating quick-search command bar
gemseek-gui                          # full desktop workspace window (F11 fullscreen)
```

### Status & Cleanup

```bash
gemseek status
gemseek remove ./old-folder --vacuum
gemseek remove --all --vacuum
gemseek auth clear
```

---

## Privacy & Rate Limits

- **Cloud embeddings:** file chunks and semantic search queries (`--mode hybrid` / `--mode vector`) are sent to the Gemini API (`generativelanguage.googleapis.com/v1`) to generate vectors. Embeddings, text excerpts, and metadata stay locally in SQLite. `--mode keyword` is 100% local and offline.
- **Free tier vs. paid tier:** Google AI Studio free tier enforces **100 RPM / 30K TPM / 1,000 RPD** (resetting at midnight Pacific Time) and inputs on free tier may be used by Google to improve products. Use a paid-tier project for sensitive documents and pass `--unlimited` or custom `--rpm`/`--tpm`/`--rpd`.
- **Default secret guard:** `.gitignore`/`.ignore` rules are honored even outside git repositories, dependency/build directories (`node_modules`, `target`, `.git`, `.venv`, etc.) are skipped, and common credential files (`.env`, `.env.*` except examples/templates, `id_rsa`, `*.pem`, `*.key`, `credentials.json`, `service-account*.json`, etc.) are excluded unless `--include-secrets` is passed.

---

## Architecture

- [`src/`](src/) — core `gemseek` library, CLI binary, daemon, SQLite/FTS5 store, rate limiter, multimodal chunkers, and `ratatui` TUI (`src/tui/`).
- [`crates/gemseek-gui/`](crates/gemseek-gui/) — native GPUI desktop workspace and floating quick launcher consuming `gemseek` directly (no duplicate index or IPC daemon required).

## License

Licensed under the [MIT License](LICENSE).
