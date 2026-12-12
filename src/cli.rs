use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::config::{
    DEFAULT_AUDIO_CHUNK_SECS, DEFAULT_CONCURRENCY, DEFAULT_DAEMON_INTERVAL_SECS, DEFAULT_RPD_LIMIT,
    DEFAULT_RPM_LIMIT, DEFAULT_TPM_LIMIT, DEFAULT_VIDEO_CHUNK_SECS,
};
use crate::desktop::AppTab;
use crate::types::{FileKind, SearchMode};

#[derive(Debug, Parser)]
#[command(
    name = "gemseek",
    version,
    about = "Lightweight multimodal local file semantic search powered by the Gemini Embedding API"
)]
pub struct Cli {
    /// Path to the local SQLite index database
    #[arg(long, global = true, env = "GEMSEEK_DB", value_name = "PATH")]
    pub db: Option<PathBuf>,

    /// Gemini API key (overrides GEMINI_API_KEY env var and stored config)
    #[arg(long, global = true, value_name = "KEY", hide_env_values = true)]
    pub api_key: Option<String>,

    /// Gemini embedding model (default: gemini-embedding-2)
    #[arg(long, global = true, value_name = "MODEL")]
    pub model: Option<String>,

    /// Output embedding dimensions (128..=3072, default: 768)
    #[arg(long, global = true, value_name = "USIZE")]
    pub dim: Option<usize>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Index local files or directories into the SQLite vector + FTS5 database
    Index(IndexArgs),

    /// Search indexed files using hybrid, semantic vector, or offline keyword retrieval
    Search(SearchArgs),

    /// Show database statistics, indexed roots, and active API key configuration
    #[command(alias = "stats")]
    Status(StatusArgs),

    /// Remove indexed files or directories from the database
    Remove(RemoveArgs),

    /// Manage stored Gemini API credentials
    Auth(AuthArgs),

    /// Run and manage the continuous background indexing daemon
    Daemon(DaemonArgs),

    /// Full-featured, mouse-interactive terminal workspace (Search, Folders, Daemon, Settings)
    Tui(TuiArgs),

    /// Generate shell Tab-completion script (bash, zsh, fish, powershell, elvish)
    Completions(CompletionsArgs),
}

#[derive(Debug, Args)]
pub struct TuiArgs {
    /// Optional initial query
    #[arg(value_name = "QUERY")]
    pub query: Option<String>,

    /// Retrieval mode used when pressing Enter (hybrid, vector, keyword)
    #[arg(long, value_enum, default_value_t = SearchMode::Hybrid)]
    pub mode: SearchMode,

    /// Initial workspace tab to open (search, folders, daemon, settings)
    #[arg(long, value_enum, default_value_t = AppTab::Search)]
    pub tab: AppTab,
}

#[derive(Debug, Args)]
pub struct CompletionsArgs {
    /// Target shell
    #[arg(value_enum, value_name = "SHELL")]
    pub shell: clap_complete::Shell,
}

/// Shared file discovery and chunking filters.
#[derive(Debug, Clone, Args)]
pub struct FilterArgs {
    /// File modalities to include (comma-separated or repeatable: text,code,doc,pdf,image,audio,video)
    #[arg(long, value_enum, value_delimiter = ',', value_name = "KIND")]
    pub kinds: Vec<FileKind>,

    /// Skip office, presentation, spreadsheet, and ebook documents
    #[arg(long)]
    pub no_docs: bool,

    /// Skip image files
    #[arg(long)]
    pub no_images: bool,

    /// Skip PDF files
    #[arg(long)]
    pub no_pdf: bool,

    /// Skip audio files
    #[arg(long)]
    pub no_audio: bool,

    /// Skip video files
    #[arg(long)]
    pub no_video: bool,

    /// Skip non-media files larger than this size in MB
    #[arg(long, default_value_t = 25, value_name = "MB")]
    pub max_size: u64,

    /// Skip audio/video files larger than this size in MB (0 = unlimited)
    #[arg(long, default_value_t = 2048, value_name = "MB")]
    pub max_media_size: u64,

    /// Number of PDF pages per embedding chunk (1..=6)
    #[arg(long, default_value_t = 1, value_name = "1..=6")]
    pub pdf_pages: usize,

    /// Audio chunk duration in seconds (10..=180)
    #[arg(long, default_value_t = DEFAULT_AUDIO_CHUNK_SECS, value_name = "10..=180")]
    pub audio_secs: usize,

    /// Video chunk duration in seconds (10..=120)
    #[arg(long, default_value_t = DEFAULT_VIDEO_CHUNK_SECS, value_name = "10..=120")]
    pub video_secs: usize,

    /// Do not extract separate audio-track chunks from video files
    #[arg(long)]
    pub no_video_audio: bool,

    /// Render Office/presentation files via LibreOffice to PDF for visual slide/page embeddings
    #[arg(long)]
    pub visual_docs: bool,

    /// Do not respect .gitignore / .ignore rules
    #[arg(long)]
    pub no_ignore: bool,

    /// Include hidden files and directories (still respects secret guards unless --include-secrets)
    #[arg(long)]
    pub hidden: bool,

    /// Allow indexing common secret/credential files (.env, *.pem, id_rsa, etc.)
    #[arg(long)]
    pub include_secrets: bool,

    /// Keep stale index entries for files deleted from indexed directories
    #[arg(long)]
    pub no_prune: bool,
}

/// Shared sliding-window Gemini quota pacing flags.
#[derive(Debug, Clone, Args)]
pub struct RateLimitArgs {
    /// Max embedding requests per minute (0 = unlimited)
    #[arg(long, default_value_t = DEFAULT_RPM_LIMIT, value_name = "N")]
    pub rpm: usize,

    /// Max embedding tokens per minute (0 = unlimited)
    #[arg(long, default_value_t = DEFAULT_TPM_LIMIT, value_name = "N")]
    pub tpm: u64,

    /// Max embedding requests per day in Pacific Time (0 = unlimited)
    #[arg(long, default_value_t = DEFAULT_RPD_LIMIT, value_name = "N")]
    pub rpd: usize,

    /// Disable local RPM, TPM, and RPD pacing (useful on paid tier)
    #[arg(long)]
    pub unlimited: bool,
}

#[derive(Debug, Args)]
pub struct IndexArgs {
    /// Files or directories to index (defaults to current directory)
    #[arg(default_value = ".", value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// Estimate chunks, tokens, and API cost without calling Gemini or modifying the index
    #[arg(long)]
    pub dry_run: bool,

    #[command(flatten)]
    pub filter: FilterArgs,

    /// Maximum concurrent Gemini embedding requests
    #[arg(long, default_value_t = DEFAULT_CONCURRENCY, value_name = "N")]
    pub concurrency: usize,

    /// Re-chunk and re-verify all files even if size/mtime/hash appear unchanged
    #[arg(long)]
    pub force: bool,

    #[command(flatten)]
    pub rate: RateLimitArgs,

    /// Wait until midnight Pacific Time when daily quota resets instead of pausing and exiting
    #[arg(long)]
    pub wait_daily: bool,

    /// Register path(s) and run indexing in a detached background daemon
    #[arg(short = 'b', long)]
    pub background: bool,

    /// Rescan interval in seconds when running in background daemon mode
    #[arg(long, default_value_t = DEFAULT_DAEMON_INTERVAL_SECS, value_name = "SECS")]
    pub interval: u64,

    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Natural-language query or keywords
    #[arg(value_name = "QUERY")]
    pub query: Option<String>,

    /// Optional query image for visual or cross-modal search
    #[arg(long, value_name = "PATH")]
    pub image: Option<PathBuf>,

    /// Optional query audio clip for audio or cross-modal search
    #[arg(long, value_name = "PATH")]
    pub audio: Option<PathBuf>,

    /// Optional query video clip for video or cross-modal search
    #[arg(long, value_name = "PATH")]
    pub video: Option<PathBuf>,

    /// Retrieval mode: hybrid (vector + FTS5), vector, or offline keyword (FTS5)
    #[arg(long, value_enum, default_value_t = SearchMode::Hybrid)]
    pub mode: SearchMode,

    /// Filter by file modality (repeatable or comma-separated)
    #[arg(long = "kind", value_enum, value_delimiter = ',', value_name = "KIND")]
    pub kinds: Vec<FileKind>,

    /// Restrict results to files under this path prefix
    #[arg(long, value_name = "PREFIX")]
    pub path: Option<String>,

    /// Filter by file extension (repeatable or comma-separated, e.g. rs,md)
    #[arg(long = "ext", value_delimiter = ',', value_name = "EXT")]
    pub exts: Vec<String>,

    /// Maximum number of results to display
    #[arg(short = 'n', long, default_value_t = 10, value_name = "N")]
    pub limit: usize,

    /// Return individual matching chunks instead of grouping by file
    #[arg(long)]
    pub chunks: bool,

    /// Minimum cosine similarity threshold (default: automatic noise filter; pass 0 to show all)
    #[arg(long, value_name = "F32")]
    pub min_score: Option<f32>,

    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    /// Indexed file or directory paths to remove
    #[arg(value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// Remove all indexed entries
    #[arg(long)]
    pub all: bool,

    /// Reclaim SQLite disk space with VACUUM after removal
    #[arg(long)]
    pub vacuum: bool,

    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub action: AuthAction,
}

#[derive(Debug, Subcommand)]
pub enum AuthAction {
    /// Save a Gemini API key to ~/.config/gemseek/config.json (reads stdin if --api-key omitted)
    Set,

    /// Show active API key source and masked value
    Status {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Remove any API key saved in ~/.config/gemseek/config.json
    Clear,
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub action: DaemonAction,
}

#[derive(Debug, Subcommand)]
pub enum DaemonAction {
    /// Start the detached background indexing daemon (optionally registering paths)
    Start(DaemonStartArgs),

    /// Add one or more folders/files to the daemon watch list
    Add(DaemonAddArgs),

    /// Remove folder(s)/file(s) from the daemon watch list
    Remove(DaemonRemoveArgs),

    /// Show live daemon status, quota counters, and watched paths
    Status(StatusArgs),

    /// View or follow daemon logs
    Logs(DaemonLogsArgs),

    /// Stop the running background daemon gracefully
    Stop(StatusArgs),

    /// Run the daemon loop in the foreground (used internally and by systemd)
    Run(DaemonRunArgs),

    /// Install and enable a Linux systemd --user service (`gemseek.service`)
    InstallService,

    /// Disable and remove the Linux systemd --user service
    UninstallService,
}

#[derive(Debug, Args)]
pub struct DaemonStartArgs {
    /// Optional files or directories to watch (defaults to existing watch roots, or `.` if none)
    #[arg(value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    #[command(flatten)]
    pub filter: FilterArgs,

    #[command(flatten)]
    pub rate: RateLimitArgs,

    /// Maximum concurrent Gemini embedding requests
    #[arg(long, default_value_t = DEFAULT_CONCURRENCY, value_name = "N")]
    pub concurrency: usize,

    /// Seconds between incremental directory scans while idle
    #[arg(long, default_value_t = DEFAULT_DAEMON_INTERVAL_SECS, value_name = "SECS")]
    pub interval: u64,

    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DaemonAddArgs {
    /// Files or directories to add to the daemon watch list (defaults to current directory)
    #[arg(default_value = ".", value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    #[command(flatten)]
    pub filter: FilterArgs,

    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DaemonRemoveArgs {
    /// Watched paths to remove
    #[arg(value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// Remove all watched paths
    #[arg(long)]
    pub all: bool,

    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DaemonLogsArgs {
    /// Number of trailing lines to show
    #[arg(short = 'n', long, default_value_t = 50, value_name = "N")]
    pub lines: usize,

    /// Stream appended log lines until Ctrl-C
    #[arg(short = 'f', long)]
    pub follow: bool,
}

#[derive(Debug, Args)]
pub struct DaemonRunArgs {
    /// Override RPM limit (0 = unlimited)
    #[arg(long, value_name = "N")]
    pub rpm: Option<usize>,

    /// Override TPM limit (0 = unlimited)
    #[arg(long, value_name = "N")]
    pub tpm: Option<u64>,

    /// Override daily RPD limit (0 = unlimited)
    #[arg(long, value_name = "N")]
    pub rpd: Option<usize>,

    /// Disable local RPM, TPM, and RPD pacing
    #[arg(long)]
    pub unlimited: bool,

    /// Override concurrent embedding requests
    #[arg(long, value_name = "N")]
    pub concurrency: Option<usize>,

    /// Override rescan interval in seconds
    #[arg(long, value_name = "SECS")]
    pub interval: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_defaults_to_current_directory_when_no_path_given() {
        let cli = Cli::try_parse_from(["gemseek", "index"]).unwrap();
        let Commands::Index(args) = cli.command else {
            panic!("expected Index subcommand");
        };
        assert_eq!(args.paths, vec![PathBuf::from(".")]);
        assert!(!args.background);
        assert_eq!(args.rate.rpm, DEFAULT_RPM_LIMIT);

        let cli2 = Cli::try_parse_from(["gemseek", "index", "a", "b"]).unwrap();
        let Commands::Index(args2) = cli2.command else {
            panic!("expected Index subcommand");
        };
        assert_eq!(args2.paths, vec![PathBuf::from("a"), PathBuf::from("b")]);
    }

    #[test]
    fn parses_background_unlimited_and_daemon_commands() {
        let cli = Cli::try_parse_from([
            "gemseek",
            "index",
            "--background",
            "--unlimited",
            "--pdf-pages",
            "4",
            "./docs",
        ])
        .unwrap();
        let Commands::Index(args) = cli.command else {
            panic!("expected Index");
        };
        assert!(args.background);
        assert!(args.rate.unlimited);
        assert_eq!(args.filter.pdf_pages, 4);

        let d1 = Cli::try_parse_from([
            "gemseek",
            "daemon",
            "start",
            "./docs",
            "--rpm",
            "80",
            "--interval",
            "120",
        ])
        .unwrap();
        let Commands::Daemon(DaemonArgs {
            action: DaemonAction::Start(st),
        }) = d1.command
        else {
            panic!("expected daemon start");
        };
        assert_eq!(st.paths, vec![PathBuf::from("./docs")]);
        assert_eq!(st.rate.rpm, 80);
        assert_eq!(st.interval, 120);

        assert!(Cli::try_parse_from(["gemseek", "daemon", "add", "."]).is_ok());
        assert!(Cli::try_parse_from(["gemseek", "daemon", "remove", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["gemseek", "daemon", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["gemseek", "daemon", "logs", "-f", "-n", "20"]).is_ok());
        assert!(Cli::try_parse_from(["gemseek", "daemon", "stop"]).is_ok());
        assert!(Cli::try_parse_from(["gemseek", "daemon", "install-service"]).is_ok());
    }

    #[test]
    fn parses_media_and_doc_flags() {
        let cli = Cli::try_parse_from([
            "gemseek",
            "index",
            "--no-video",
            "--no-docs",
            "--max-media-size",
            "512",
            "--audio-secs",
            "90",
            "--video-secs",
            "45",
            "--no-video-audio",
            "--visual-docs",
            "./media",
        ])
        .unwrap();
        let Commands::Index(args) = cli.command else {
            panic!("expected Index");
        };
        assert!(args.filter.no_video);
        assert!(args.filter.no_docs);
        assert_eq!(args.filter.max_media_size, 512);
        assert_eq!(args.filter.audio_secs, 90);
        assert_eq!(args.filter.video_secs, 45);
        assert!(args.filter.no_video_audio);
        assert!(args.filter.visual_docs);

        let s = Cli::try_parse_from([
            "gemseek",
            "search",
            "--audio",
            "clip.flac",
            "--video",
            "scene.mkv",
            "--kind",
            "audio,video,doc",
        ])
        .unwrap();
        let Commands::Search(sa) = s.command else {
            panic!("expected Search");
        };
        assert_eq!(sa.audio, Some(PathBuf::from("clip.flac")));
        assert_eq!(sa.video, Some(PathBuf::from("scene.mkv")));
        assert_eq!(
            sa.kinds,
            vec![FileKind::Audio, FileKind::Video, FileKind::Doc]
        );

        let c_bash = Cli::try_parse_from(["gemseek", "completions", "bash"]).unwrap();
        assert!(matches!(c_bash.command, Commands::Completions(_)));
        let c_zsh = Cli::try_parse_from(["gemseek", "completions", "zsh"]).unwrap();
        assert!(matches!(c_zsh.command, Commands::Completions(_)));
        let c_fish = Cli::try_parse_from(["gemseek", "completions", "fish"]).unwrap();
        assert!(matches!(c_fish.command, Commands::Completions(_)));

        let s_alias =
            Cli::try_parse_from(["gemseek", "search", "hello", "--kind", "docs,img"]).unwrap();
        let Commands::Search(sa2) = s_alias.command else {
            panic!("expected Search");
        };
        assert_eq!(sa2.kinds, vec![FileKind::Doc, FileKind::Image]);
    }

    #[test]
    fn parses_tui_command() {
        let cli = Cli::try_parse_from([
            "gemseek",
            "tui",
            "mapreduce",
            "--mode",
            "keyword",
            "--tab",
            "daemon",
        ])
        .unwrap();
        let Commands::Tui(args) = cli.command else {
            panic!("expected Tui");
        };
        assert_eq!(args.query.as_deref(), Some("mapreduce"));
        assert_eq!(args.mode, SearchMode::Keyword);
        assert_eq!(args.tab, AppTab::Daemon);
        assert!(Cli::try_parse_from(["gemseek", "tui"]).is_ok());
    }
}
