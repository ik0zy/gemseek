# gemseek

Lightweight multimodal local file semantic search powered by Google's **Gemini Embedding API** (`gemini-embedding-2`) and local **SQLite** (cosine similarity + FTS5 hybrid search).

- **Multimodal in one shared vector space:** text, source code, PDFs (split per page, with OCR + visual page understanding), and images (PNG, JPEG, WebP, GIF, BMP, TIFF).
- **Light footprint:** no local ML model weights or GPU required; compiled as a single Rust binary backed by a reusable library crate (`gemseek`) for future desktop/Tauri or MCP integrations.
- **Hybrid + offline fallback:** combines semantic vector search with SQLite FTS5 BM25 via Reciprocal Rank Fusion, plus `--mode keyword` for 100% offline search without calling the API.
- **Incremental & deduplicated:** tracks file `(size, mtime)` and `blake3` hashes so unchanged, copied, or moved files reuse cached vectors with zero extra API calls.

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
# or save locally:
gemseek auth set
gemseek auth status
```

## Privacy & Cost Notes

- **Cloud embedding:** chunks of indexed files and search queries (except `--mode keyword`) are sent to the Gemini API (`generativelanguage.googleapis.com/v1`) to compute embeddings. Vectors and metadata stay on your machine in SQLite (`~/.local/share/gemseek/index.db` by default).
- **Free tier vs. paid tier:** Google AI Studio free-tier inputs may be used by Google to improve its products. For private or sensitive files, use a paid-tier project.
- **Default secret guard:** `.gitignore`/`.ignore` rules are respected (even outside git repos), noisy build/dependency dirs (`node_modules`, `target`, `.git`, `.venv`, etc.) are skipped, and common credential files (`.env`, `.env.*` except `.env.example`/`.sample`/`.template`, `id_rsa`, `*.pem`, `*.key`, `credentials.json`, `service-account*.json`, etc.) are excluded unless `--include-secrets` is passed.
- **PDF & image limits:** PDFs are split into 1-page chunks by default (`--pdf-pages 1..=6`; Gemini Embedding 2 handles up to 6 pages per request and recommends 1 page for best quality). Non-PNG/JPEG images or images wider/taller than `2048px` are transcoded/downscaled in memory before sending.

## Usage

### Preview indexing cost before sending anything

```bash
gemseek index --dry-run            # current directory & subfolders
gemseek index ./my-folder --dry-run
```

### Index local files

```bash
gemseek index                      # current directory & subfolders (.)
gemseek index ./notes ./src ./papers
gemseek index ./docs --no-images --pdf-pages 1
gemseek index ./project --json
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
