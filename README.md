# gemseek

Lightweight multimodal local file semantic search powered by Google's **Gemini Embedding API** (`gemini-embedding-2`) and local **SQLite** (cosine similarity + FTS5 hybrid search).

- **Multimodal in one shared vector space:** text, source code, PDFs (split into configurable 1–6 page chunks with OCR + visual page understanding), and images (PNG, JPEG, WebP, GIF, BMP, TIFF).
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
gemseek index ./notes ./src ./papers
gemseek index ./docs --no-images --pdf-pages 1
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

# Filter to code / PDFs / images / paths / extensions
gemseek search "verify bearer token expiration" --kind code
gemseek search "ocean floor volcanic vents" --kind pdf -n 5
gemseek search "sunset over mountains" --kind image

# Image-to-image or multimodal query
gemseek search --image ./query.png --kind image
gemseek search "similar diagram with dark background" --image ./sketch.png

# 100% offline keyword search (no API key or network needed)
gemseek search "verify_jwt_token" --mode keyword

# Machine-readable JSON output
gemseek search "database migrations" --json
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
- **PDF & image limits:** Gemini Embedding 2 handles up to 6 PDF pages per request (`--pdf-pages 1..=6`; 1 page gives finest granularity, 3–4 saves RPD quota on large books). Non-PNG/JPEG images or images wider/taller than `2048px` are transcoded/downscaled in memory before sending.
