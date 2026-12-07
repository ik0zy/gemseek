use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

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
}

#[derive(Debug, Args)]
pub struct IndexArgs {
    /// Files or directories to index (defaults to current directory)
    #[arg(default_value = ".", value_name = "PATH")]
    pub paths: Vec<PathBuf>,

    /// Estimate chunks, tokens, and API cost without calling Gemini or modifying the index
    #[arg(long)]
    pub dry_run: bool,

    /// File modalities to include (comma-separated or repeatable: text,code,pdf,image)
    #[arg(long, value_delimiter = ',', value_name = "KIND")]
    pub kinds: Vec<FileKind>,

    /// Skip image files
    #[arg(long)]
    pub no_images: bool,

    /// Skip PDF files
    #[arg(long)]
    pub no_pdf: bool,

    /// Skip files larger than this size in MB
    #[arg(long, default_value_t = 25, value_name = "MB")]
    pub max_size: u64,

    /// Number of PDF pages per embedding chunk (1..=6)
    #[arg(long, default_value_t = 1, value_name = "1..=6")]
    pub pdf_pages: usize,

    /// Maximum concurrent Gemini embedding requests
    #[arg(long, default_value_t = 4, value_name = "N")]
    pub concurrency: usize,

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

    /// Re-chunk and re-verify all files even if size/mtime/hash appear unchanged
    #[arg(long)]
    pub force: bool,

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

    /// Retrieval mode: hybrid (vector + FTS5), vector, or offline keyword (FTS5)
    #[arg(long, value_enum, default_value_t = SearchMode::Hybrid)]
    pub mode: SearchMode,

    /// Filter by file modality (repeatable or comma-separated)
    #[arg(long = "kind", value_delimiter = ',', value_name = "KIND")]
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

    /// Minimum cosine similarity threshold (applied to vector scores)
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

        let cli2 = Cli::try_parse_from(["gemseek", "index", "a", "b"]).unwrap();
        let Commands::Index(args2) = cli2.command else {
            panic!("expected Index subcommand");
        };
        assert_eq!(args2.paths, vec![PathBuf::from("a"), PathBuf::from("b")]);
    }
}
