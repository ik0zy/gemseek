# gemseek

Lightweight multimodal local file semantic search powered by Google's **Gemini Embedding API** (`gemini-embedding-2`) and local **SQLite** (cosine similarity + FTS5 hybrid search).

- **Universal multimodal in one shared vector space:**
  - **Text & rich text:** `.txt`, `.md`, `.rst`, `.org`, `.tex`, `.json`, `.yaml`, `.toml`, `.csv`, `.tsv`, `.log`, `.ipynb` (Jupyter notebooks), `.srt`/`.vtt`/`.ass` (subtitles), `.lrc` (synced lyrics), `.eml`/`.mhtml` (emails), `.html`, `.xml`, with UTF-8 / UTF-16 / Windows-1252 decoding.
  - **Source code:** Rust, Python, JS/TS, Go, C/C++, Java, Kotlin, Swift, Zig, Shell, SQL, Nix, Dockerfile, Makefile, and 50+ more.
  - **Office, presentations, spreadsheets & ebooks (`doc`):** `.pptx`, `.pptm`, `.ppsx`, `.potx`, `.ppt`, `.docx`, `.docm`, `.dotx`, `.doc`, `.xlsx`, `.xlsm`, `.xlsb`, `.xls`, `.ods`, `.odt`, `.odp`, `.rtf`, `.epub`, `.fb2`, `.pages`, `.numbers` (pure-Rust extractors built in; optional LibreOffice `soffice` for legacy `.ppt`/`.doc` and `--visual-docs` slide rendering).
  - **PDFs (`pdf`):** split into configurable 1–6 page chunks with text + visual page understanding.
  - **Images (`image`):** `.png`, `.jpg`, `.webp`, `.gif`, `.bmp`, `.tiff`, `.ico`, `.qoi`, `.tga`, `.pnm`, plus `.heic`/`.heif`/`.avif`/`.jxl`/`.svg` (via optional `heif-convert` / `magick` / `ffmpeg`).
  - **Audio (`audio`):** `.mp3`, `.flac`, `.wav`, `.m4a`, `.aac`, `.ogg`, `.opus`, `.wma`, `.aiff`, `.alac`, `.ape`, `.wv`, `.mka`, `.amr`, `.ac3`, `.dts`, `.mid` (streamed & chunked via `ffmpeg`/`ffprobe`, default 120s chunks with 5s overlap; automatically indexes embedded `lyrics`/`USLT`/Vorbis tags and sidecar `.lrc` files into FTS5 at zero extra API cost).
  - **Video (`video`):** `.mkv`, `.mp4`, `.mov`, `.webm`, `.avi`, `.m4v`, `.wmv`, `.flv`, `.mpg`, `.mpeg`, `.m2ts`, `.mts`, `.vob`, `.ogv`, `.3gp`, `.rmvb` (downscaled H.264 visual clips + separate audio-track embeddings + embedded subtitle FTS5 indexing via `ffmpeg`/`ffprobe`).
- **Light footprint:** no local ML model weights or GPU required; compiled as a single Rust binary backed by a reusable library crate (`gemseek`) for future desktop/Tauri or MCP integrations.
- **Resumable & rate-limit aware:** saves every embedded chunk immediately to SQLite (`pending_embeddings`), parses Gemini HTTP 429 `RetryInfo` / `"Please retry in Xs"` delays, and paces requests within free-tier quotas by default (`90 RPM`, `27K TPM`, `950 RPD`).
- **Continuous background daemon:** watch large folders (like `~/Documents`) over days or weeks — automatically pausing when limits hit, waking when limits or midnight Pacific Time RPD reset, and picking up new/edited/renamed/deleted files.
- **Hybrid + offline fallback:** combines semantic vector search with SQLite FTS5 BM25 via Reciprocal Rank Fusion, plus `--mode keyword` for 100% offline search without calling the API.

## Build & Install

```bash
cargo build --release
# Binary will be at ./target/release/gemseek
```

Or install into `~/.cargo/bin`:

```bash
cargo install --path .
```

### Shell Tab Completion

```bash
# Bash (auto-loaded by bash-completion)
mkdir -p ~/.local/share/bash-completion/completions
gemseek completions bash > ~/.local/share/bash-completion/completions/gemseek

# Fish
mkdir -p ~/.config/fish/completions
gemseek completions fish > ~/.config/fish/completions/gemseek.fish

# Zsh (ensure ~/.zfunc is in $fpath before compinit)
mkdir -p ~/.zfunc
gemseek completions zsh > ~/.zfunc/_gemseek
```

## Authentication

`gemseek` looks for your Gemini API key in this order:
1. `--api-key <KEY>` CLI flag
2. `GEMINI_API_KEY` environment variable
3. `~/.config/gemseek/config.json` (saved with `0600` permissions via `gemseek auth set`)

```bash
export GEMINI_API_KEY="your-key-here"
# or save locally (recommended if using the background daemon / systemd):
gemseek auth set
gemseek auth status
```

## Rate Limits, Pacing & Resumability

Google AI Studio's free tier for `gemini-embedding-2` enforces **100 RPM**, **30,000 TPM**, and **1,000 RPD** (resetting at midnight Pacific Time). By default, `gemseek` paces itself to **`--rpm 90 --tpm 27000 --rpd 950`** (reserving 50 requests/day for interactive searches) and automatically sleeps and retries when an RPM/TPM window fills up.

- **Override limits (or paid tier):** pass `--rpm`, `--tpm`, `--rpd`, or `--unlimited`.
- **Huge PDFs:** use `--pdf-pages 3` or `--pdf-pages 4` (max `6`) to cut PDF API calls 3–4× while staying safely under the 8,192-token/request cap.
- **Resumable partial-file cache:** completed chunks are persisted immediately as each API call finishes, so an RPD pause or `Ctrl-C` midway through a 500-page PDF keeps all progress for the next run.

## Usage

### Preview indexing cost before sending anything

```bash
gemseek index --dry-run            # current directory & subfolders
gemseek index ./my-folder --dry-run
```

### Foreground indexing

```bash
gemseek index                      # current directory & subfolders (.)
gemseek index --pdf-pages 4        # faster & fewer RPD calls on large PDFs
gemseek index ./notes ./src ./papers ./lectures
gemseek index ./docs --no-images --no-video --pdf-pages 1
gemseek index ./slides --visual-docs   # render PPTX/DOCX via LibreOffice for visual slide search
gemseek index ./media --audio-secs 120 --video-secs 60 --max-media-size 4096
gemseek index ./project --unlimited --json
```

### Background daemon (multi-day indexing & auto-sync)

```bash
# Register current folder (or explicit paths) and launch detached background daemon
gemseek index --background --pdf-pages 4
gemseek daemon start ~/Documents --pdf-pages 4 --interval 60

# Inspect live progress, quota countdown, or logs
gemseek daemon status
gemseek daemon logs -f

# Manage watched folders or stop
gemseek daemon add ~/Projects
gemseek daemon remove ~/Projects
gemseek daemon stop
```

On Linux with `systemd --user`, you can also auto-start the daemon on login/reboot (save your API key with `gemseek auth set` first):

```bash
gemseek daemon install-service
gemseek daemon uninstall-service
```

### Search

```bash
# Hybrid (semantic vector + FTS5 keyword)
gemseek search "fermenting sourdough starter"

# Filter to code / docs / PDFs / images / audio / video / paths / extensions
gemseek search "verify bearer token expiration" --kind code
gemseek search "quarterly revenue forecast" --kind doc
gemseek search "ocean floor volcanic vents" --kind pdf -n 5
gemseek search "sunset over mountains" --kind image
gemseek search "piano melody in minor key" --kind audio
gemseek search "whiteboard architecture diagram" --kind video

# Cross-modal search by image, audio, or video clip
gemseek search --image ./query.png --kind image
gemseek search --audio ./sample.flac --kind audio
gemseek search --video ./clip.mkv --kind video
gemseek search "similar diagram with dark background" --image ./sketch.png

# 100% offline keyword search (no API key or network needed)
gemseek search "verify_jwt_token" --mode keyword

# Include low-similarity vector matches (disable automatic relevance noise filter)
gemseek search "broad topic" --min-score 0

# Machine-readable JSON output
gemseek search "database migrations" --json
```

### Interactive TUI & Native GPUI Desktop App

- **Terminal Workstation TUI (`gemseek tui`):** Full-featured, mouse-interactive Obsidian terminal workspace built with `ratatui` matching the desktop app across 4 tabs (`Search`, `Folders`, `Daemon`, `Settings` — switch via clicks or `Alt+1..4`, or launch directly with `--tab`). Typing runs instant offline FTS5 search (0 API calls) with live syntax-tinted & query-highlighted code/text previews plus async true-color half-block (`▀`) image, video frame, and PDF page previews; press `Enter` or click `Search ↵` for 1 Gemini semantic/cross-modal search, double-click or `Enter` again to open, scroll with mouse wheel, drag the split divider, `Ctrl+E` to expand preview, `Ctrl+F` to attach media, `F1` for full controls.
- **Raycast-style Quick Launcher (`gemseek-gui --launcher`):** Centered floating native GPUI command bar (Wayland + Vulkan, 0 MB RAM / 0% CPU when closed). Bind to a desktop shortcut such as `Alt+Space`; press `Ctrl+,` to open the full app.
- **Full Desktop App (`gemseek-gui`):** Fullscreen-capable (`F11`) desktop workspace with Search (including real image thumbnails and media query attachment), Folders & Index management, live Daemon & Usage monitor + logs, and Settings & API Key management.

```bash
gemseek tui                          # full mouse-interactive terminal workstation
gemseek tui --tab daemon             # open directly on Daemon & Usage monitor
gemseek-gui --launcher               # Raycast-style floating quick search
gemseek-gui                          # full desktop workspace window
```

### Status, Cleanup, and Auth

```bash
gemseek status
gemseek remove ./old-folder --vacuum
gemseek remove --all --vacuum
gemseek auth clear
```

## Privacy & Limits Notes

- **Cloud embedding:** chunks of indexed files and search queries (except `--mode keyword`) are sent to the Gemini API (`generativelanguage.googleapis.com/v1`) to compute embeddings. Vectors and metadata stay on your machine in SQLite (`~/.local/share/gemseek/index.db` by default).
- **Free tier vs. paid tier:** Google AI Studio free-tier inputs may be used by Google to improve its products. For private or sensitive files, use a paid-tier project.
- **Default secret guard:** `.gitignore`/`.ignore` rules are respected (even outside git repos), noisy build/dependency dirs (`node_modules`, `target`, `.git`, `.venv`, etc.) are skipped, and common credential files (`.env`, `.env.*` except `.env.example`/`.sample`/`.template`, `id_rsa`, `*.pem`, `*.key`, `credentials.json`, `service-account*.json`, etc.) are excluded unless `--include-secrets` is passed.
- **PDF, image, audio & video limits:**
  - **PDFs:** Gemini Embedding 2 handles up to 6 PDF pages per request (`--pdf-pages 1..=6`; 1 page gives finest granularity, 3–4 saves RPD quota on large books).
  - **Images:** Non-PNG/JPEG images or images wider/taller than `2048px` are transcoded/downscaled in memory before sending; `.heic`/`.avif`/`.svg` use `heif-convert`, `magick`, or `ffmpeg` if installed.
  - **Audio & Video:** Requires `ffmpeg` and `ffprobe` in `PATH` (`gemseek status` shows detected tools). Audio is chunked up to 180s (`--audio-secs`, default 120s); video visual clips are chunked up to 120s (`--video-secs`, default 60s) at `<=720p` and `<=32` frames. Because Gemini's video encoder ignores audio tracks inside videos, `gemseek` also embeds the audio track separately (disable with `--no-video-audio`) and indexes embedded subtitles into FTS5. Use `--max-media-size <MB>` (default `2048`, `0` = unlimited) to control the media size cap.
