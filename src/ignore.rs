use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

use crate::error::{GemseekError, Result};
use crate::types::FileKind;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
];

const DOC_EXTENSIONS: &[&str] = &[
    "docx", "doc", "docm", "dotx", "dot", "pptx", "ppt", "pptm", "pps", "ppsx", "potx", "pot",
    "xlsx", "xls", "xlsm", "xlsb", "xla", "xlam", "odt", "ott", "odp", "otp", "ods", "ots", "rtf",
    "epub", "fb2", "pages", "key", "numbers",
];

const CODE_EXTENSIONS: &[&str] = &[
    "rs", "py", "pyi", "ipynb", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "java", "kt", "kts",
    "swift", "c", "h", "cc", "cpp", "cxx", "hpp", "cs", "rb", "php", "lua", "zig", "nim", "ex",
    "exs", "erl", "hrl", "hs", "ml", "mli", "scala", "clj", "cljs", "edn", "r", "dart", "sh",
    "bash", "zsh", "fish", "ps1", "sql", "graphql", "gql", "proto", "tf", "tfvars", "hcl", "nix",
    "vue", "svelte", "astro", "html", "htm", "css", "scss", "sass", "less", "gradle", "groovy",
    "asm", "s", "sol", "awk", "sed", "bat", "cmd", "vbs", "f90", "f95", "for", "cob", "pas", "pl",
    "pm", "tcl", "v", "sv", "vhd", "vhdl", "wgsl", "glsl", "hlsl", "metal", "cu", "cuh", "jl",
    "el", "lisp", "scm", "rkt", "pro", "fs", "fsx", "csproj", "fsproj", "vb", "sbt", "bzl",
    "meson", "ninja", "prisma", "thrift", "avsc", "fbs", "capnp", "just", "mk", "cue", "kdl",
    "ron", "plist",
];

const CODE_FILENAMES: &[&str] = &[
    "makefile",
    "dockerfile",
    "containerfile",
    "justfile",
    "rakefile",
    "gemfile",
    "vagrantfile",
    "cmakelists.txt",
];

const TEXT_EXTENSIONS: &[&str] = &[
    "md",
    "markdown",
    "mdx",
    "txt",
    "rst",
    "adoc",
    "org",
    "tex",
    "bib",
    "sty",
    "cls",
    "json",
    "jsonc",
    "jsonl",
    "yaml",
    "yml",
    "toml",
    "ini",
    "cfg",
    "conf",
    "properties",
    "xml",
    "csv",
    "tsv",
    "log",
    "nfo",
    "diff",
    "patch",
    "srt",
    "vtt",
    "ass",
    "ssa",
    "sub",
    "lrc",
    "eml",
    "mbox",
    "mhtml",
    "mht",
];

const TEXT_FILENAMES: &[&str] = &["readme", "license", "changelog", "authors", "notice"];

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "tif", "ico", "qoi", "tga", "ppm", "pgm",
    "pbm", "pnm", "heic", "heif", "avif", "jxl", "svg",
];

const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "flac", "m4a", "aac", "ogg", "oga", "opus", "wma", "aiff", "aif", "aifc", "alac",
    "amr", "ac3", "dts", "ape", "wv", "mka", "caf", "spx", "m4b", "m4r", "mp2", "ra", "au", "snd",
];

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "avi", "flv", "wmv", "m4v", "mpg", "mpeg", "m2v", "ts", "m2ts",
    "mts", "3gp", "3g2", "ogv", "vob", "rmvb", "rm", "asf", "f4v", "divx", "mxf", "nut",
];

const SECRET_EXACT_NAMES: &[&str] = &[
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".git-credentials",
    ".pgpass",
    "htpasswd",
    ".htpasswd",
    "credentials.json",
];

const SECRET_EXTENSIONS: &[&str] = &[
    "pem", "key", "p12", "pfx", "jks", "kdbx", "keystore", "ovpn",
];

/// Options controlling directory traversal and file filtering.
#[derive(Debug, Clone)]
pub struct WalkOptions {
    pub allowed_kinds: HashSet<FileKind>,
    pub max_file_bytes: u64,
    /// Separate size cap for Audio & Video files (`0` = unlimited).
    pub max_media_bytes: u64,
    pub no_ignore: bool,
    pub hidden: bool,
    pub include_secrets: bool,
    pub active_db_path: Option<PathBuf>,
}

/// Discovered indexable file metadata.
#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub root_path: String,
    pub kind: FileKind,
    pub ext: String,
    pub size_bytes: u64,
    pub mtime_ns: i64,
}

/// Result of walking one root path.
#[derive(Debug, Clone, Default)]
pub struct WalkResult {
    pub root_path: String,
    pub root_is_dir: bool,
    pub files: Vec<DiscoveredFile>,
    pub scanned: usize,
    pub skipped_secret: usize,
    pub skipped_secret_paths: Vec<String>,
    pub skipped_unsupported: usize,
    pub skipped_too_large: usize,
    pub skipped_error: usize,
    pub error_messages: Vec<(String, String)>,
}

/// Classifies a path into one of the supported modalities.
pub fn classify_path(path: &Path) -> Option<(FileKind, String)> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "pdf" {
        return Some((FileKind::Pdf, ext));
    }
    if DOC_EXTENSIONS.contains(&ext.as_str()) {
        return Some((FileKind::Doc, ext));
    }
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Some((FileKind::Image, ext));
    }
    if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        return Some((FileKind::Audio, ext));
    }
    // Note: `.ts` is TypeScript (`Code`) unless explicitly renamed/checked; check Code before Video for `.ts`.
    if CODE_EXTENSIONS.contains(&ext.as_str()) || CODE_FILENAMES.contains(&file_name.as_str()) {
        return Some((FileKind::Code, ext));
    }
    if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        return Some((FileKind::Video, ext));
    }
    if TEXT_EXTENSIONS.contains(&ext.as_str())
        || TEXT_FILENAMES.contains(&file_name.as_str())
        || file_name == ".env"
        || file_name.starts_with(".env.")
    {
        return Some((FileKind::Text, ext));
    }

    None
}

/// Returns `true` if a file matches default secret-exclusion heuristics.
pub fn is_secret_file(path: &Path) -> bool {
    let Some(name_os) = path.file_name() else {
        return false;
    };
    let name = name_os.to_string_lossy().to_ascii_lowercase();

    if name == ".env" {
        return true;
    }
    if name.starts_with(".env.")
        && !matches!(
            name.as_str(),
            ".env.example" | ".env.sample" | ".env.template"
        )
    {
        return true;
    }
    if SECRET_EXACT_NAMES.contains(&name.as_str()) {
        return true;
    }
    if name.starts_with("service-account") && name.ends_with(".json") {
        return true;
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext_lower = ext.to_ascii_lowercase();
        if SECRET_EXTENSIONS.contains(&ext_lower.as_str()) {
            return true;
        }
    }
    false
}

fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIRS.contains(&name)
}

fn db_exclusion_set(active_db_path: Option<&Path>) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    let Some(db_path) = active_db_path else {
        return set;
    };

    let canonical_base = canonicalize_maybe_missing(db_path);
    let log_path = crate::config::daemon_log_path(db_path);
    let pid_path = crate::config::daemon_pid_path(db_path);
    let log_rot = append_suffix(&log_path, ".1");
    for candidate in [
        Some(db_path.to_path_buf()),
        canonical_base.clone(),
        Some(append_suffix(db_path, "-wal")),
        Some(append_suffix(db_path, "-shm")),
        canonical_base.as_ref().map(|p| append_suffix(p, "-wal")),
        canonical_base.as_ref().map(|p| append_suffix(p, "-shm")),
        Some(log_path.clone()),
        canonicalize_maybe_missing(&log_path),
        Some(log_rot.clone()),
        canonicalize_maybe_missing(&log_rot),
        Some(pid_path.clone()),
        canonicalize_maybe_missing(&pid_path),
    ]
    .into_iter()
    .flatten()
    {
        set.insert(candidate);
    }
    set
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn canonicalize_maybe_missing(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Some(canon);
    }
    let parent = path.parent()?;
    let file_name = path.file_name()?;
    fs::canonicalize(parent).ok().map(|p| p.join(file_name))
}

/// Converts file modified timestamp into integer nanoseconds since UNIX_EPOCH.
pub fn modified_ns(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Walks a single root path (directory or individual file) applying ignore, secret, size, and kind filters.
pub fn walk_root(root: &Path, opts: &WalkOptions) -> Result<WalkResult> {
    let canonical_root = fs::canonicalize(root).map_err(|e| {
        GemseekError::InvalidConfig(format!("Cannot access `{}`: {e}", root.display()))
    })?;
    let root_meta = fs::metadata(&canonical_root)?;
    let root_is_dir = root_meta.is_dir();
    let root_str = canonical_root.to_string_lossy().to_string();
    let db_exclusions = db_exclusion_set(opts.active_db_path.as_deref());

    let mut result = WalkResult {
        root_path: root_str.clone(),
        root_is_dir,
        ..Default::default()
    };

    let mut builder = WalkBuilder::new(&canonical_root);
    builder
        .require_git(false)
        .git_ignore(!opts.no_ignore)
        .ignore(!opts.no_ignore)
        .git_global(!opts.no_ignore)
        .git_exclude(!opts.no_ignore)
        .hidden(!opts.hidden)
        .filter_entry(|entry| {
            if entry.depth() > 0 && entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !is_ignored_dir_name(&name);
            }
            true
        });

    for entry_res in builder.build() {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                result.skipped_error += 1;
                result
                    .error_messages
                    .push((root_str.clone(), format!("walk error: {err}")));
                continue;
            }
        };

        let is_file = entry.file_type().is_some_and(|ft| ft.is_file());
        if !is_file {
            continue;
        }

        let abs_path = match fs::canonicalize(entry.path()) {
            Ok(p) => p,
            Err(err) => {
                result.skipped_error += 1;
                result
                    .error_messages
                    .push((entry.path().display().to_string(), err.to_string()));
                continue;
            }
        };

        if db_exclusions.contains(&abs_path) {
            continue;
        }

        result.scanned += 1;

        if !opts.include_secrets && is_secret_file(&abs_path) {
            result.skipped_secret += 1;
            result
                .skipped_secret_paths
                .push(abs_path.to_string_lossy().to_string());
            continue;
        }

        let Some((kind, ext)) = classify_path(&abs_path) else {
            result.skipped_unsupported += 1;
            continue;
        };

        if !opts.allowed_kinds.contains(&kind) {
            result.skipped_unsupported += 1;
            continue;
        }

        let meta = match fs::metadata(&abs_path) {
            Ok(m) => m,
            Err(err) => {
                result.skipped_error += 1;
                result
                    .error_messages
                    .push((abs_path.display().to_string(), err.to_string()));
                continue;
            }
        };

        let size_bytes = meta.len();
        let size_cap = if kind.is_media() {
            opts.max_media_bytes
        } else {
            opts.max_file_bytes
        };
        if size_cap > 0 && size_bytes > size_cap {
            result.skipped_too_large += 1;
            continue;
        }

        let rel_path = if root_is_dir {
            abs_path
                .strip_prefix(&canonical_root)
                .unwrap_or(&abs_path)
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            abs_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| abs_path.to_string_lossy().to_string())
        };

        result.files.push(DiscoveredFile {
            abs_path,
            rel_path,
            root_path: root_str.clone(),
            kind,
            ext,
            size_bytes,
            mtime_ns: modified_ns(&meta),
        });
    }

    result.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(result)
}

/// Computes a streaming blake3 hash over a file on disk using a 64 KB buffer (safe for multi-GB media).
pub fn hash_file_streaming(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn classifies_supported_modalities_and_special_names() {
        assert_eq!(
            classify_path(Path::new("src/main.rs")),
            Some((FileKind::Code, "rs".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("Dockerfile")),
            Some((FileKind::Code, String::new()))
        );
        assert_eq!(
            classify_path(Path::new("notes/README.md")),
            Some((FileKind::Text, "md".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("README")),
            Some((FileKind::Text, String::new()))
        );
        assert_eq!(
            classify_path(Path::new("paper.PDF")),
            Some((FileKind::Pdf, "pdf".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("photo.webp")),
            Some((FileKind::Image, "webp".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("photo.heic")),
            Some((FileKind::Image, "heic".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("diagram.svg")),
            Some((FileKind::Image, "svg".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("slides.pptx")),
            Some((FileKind::Doc, "pptx".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("legacy.ppt")),
            Some((FileKind::Doc, "ppt".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("report.docx")),
            Some((FileKind::Doc, "docx".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("old.doc")),
            Some((FileKind::Doc, "doc".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("budget.xlsx")),
            Some((FileKind::Doc, "xlsx".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("sheet.ods")),
            Some((FileKind::Doc, "ods".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("book.epub")),
            Some((FileKind::Doc, "epub".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("memo.rtf")),
            Some((FileKind::Doc, "rtf".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("track.flac")),
            Some((FileKind::Audio, "flac".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("podcast.mp3")),
            Some((FileKind::Audio, "mp3".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("lecture.mkv")),
            Some((FileKind::Video, "mkv".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("clip.mp4")),
            Some((FileKind::Video, "mp4".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("notebook.ipynb")),
            Some((FileKind::Code, "ipynb".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("captions.srt")),
            Some((FileKind::Text, "srt".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("song.lrc")),
            Some((FileKind::Text, "lrc".to_string()))
        );
        assert_eq!(
            classify_path(Path::new("message.eml")),
            Some((FileKind::Text, "eml".to_string()))
        );
        assert_eq!(classify_path(Path::new("archive.tar.gz")), None);
    }

    #[test]
    fn secret_guard_protects_keys_and_allows_examples() {
        assert!(is_secret_file(Path::new(".env")));
        assert!(is_secret_file(Path::new(".env.production")));
        assert!(!is_secret_file(Path::new(".env.example")));
        assert!(!is_secret_file(Path::new(".env.sample")));
        assert!(!is_secret_file(Path::new(".env.template")));
        assert!(is_secret_file(Path::new("keys/id_rsa")));
        assert!(is_secret_file(Path::new("cert.pem")));
        assert!(is_secret_file(Path::new("service-account-prod.json")));
        assert!(is_secret_file(Path::new("credentials.json")));
        assert!(!is_secret_file(Path::new("config.json")));
    }

    #[test]
    fn walk_respects_gitignore_outside_git_repo_and_skips_secrets_and_db() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        fs::write(root.join(".gitignore"), "ignored.txt\nsecret_dir/\n").unwrap();
        fs::write(root.join("ignored.txt"), "should ignore").unwrap();
        fs::create_dir_all(root.join("secret_dir")).unwrap();
        fs::write(root.join("secret_dir/a.txt"), "ignored dir").unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "ignored module").unwrap();

        fs::write(root.join(".env"), "API_KEY=nope").unwrap();
        fs::write(root.join(".env.example"), "API_KEY=changeme").unwrap();
        fs::write(root.join("private.pem"), "PEM").unwrap();
        fs::write(root.join("id_rsa"), "SSH").unwrap();
        fs::write(root.join("index.db"), "sqlite").unwrap();
        fs::write(root.join("hello.rs"), "fn main() {}").unwrap();

        // Walk with hidden=true so `.env` and `.env.example` are visited by WalkBuilder
        let opts = WalkOptions {
            allowed_kinds: FileKind::ALL.into_iter().collect(),
            max_file_bytes: 1024 * 1024,
            max_media_bytes: 10 * 1024 * 1024,
            no_ignore: false,
            hidden: true,
            include_secrets: false,
            active_db_path: Some(root.join("index.db")),
        };

        let walked = walk_root(root, &opts).unwrap();
        let rels: Vec<&str> = walked.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels.contains(&"hello.rs"), "rels: {rels:?}");
        assert!(rels.contains(&".env.example"), "rels: {rels:?}");
        assert!(!rels.contains(&"ignored.txt"), "rels: {rels:?}");
        assert!(!rels.contains(&"secret_dir/a.txt"), "rels: {rels:?}");
        assert!(!rels.contains(&"node_modules/pkg/index.js"));
        assert!(!rels.contains(&".env"));
        assert!(!rels.contains(&"private.pem"));
        assert!(!rels.contains(&"id_rsa"));
        assert!(!rels.contains(&"index.db"));
        assert_eq!(walked.skipped_secret, 3);

        // With include_secrets = true, secrets are indexed
        let opts_with_secrets = WalkOptions {
            include_secrets: true,
            ..opts
        };
        let walked2 = walk_root(root, &opts_with_secrets).unwrap();
        assert_eq!(walked2.skipped_secret, 0);
        let rels2: Vec<&str> = walked2.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels2.contains(&".env"));
    }
}
