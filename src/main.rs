use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "llm-index", version)]
struct Cli {
    /// Path to config.toml (default: $XDG_CONFIG_HOME/llm-index/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, ValueEnum)]
enum Tier {
    Public,
    Private,
}

#[derive(Clone, ValueEnum)]
enum WorkerRole {
    Scan,
    Extract,
    Watch,
    Validate,
    #[value(hide = true)]
    SelftestScan,
    #[value(hide = true)]
    SelftestExtract,
}

#[derive(Subcommand)]
enum Command {
    /// Long-running indexing service
    Index {
        /// Check the sandbox on this host and exit
        #[arg(long)]
        self_test: bool,
    },
    /// Sandboxed worker child of `index`
    Worker {
        #[arg(long, value_enum)]
        role: WorkerRole,
        #[arg(long)]
        root: Option<String>,
    },
    /// MCP server on stdio (read-only)
    Mcp {
        #[arg(long, value_enum)]
        tier: Tier,
    },
    /// Show index status
    Status {
        #[arg(long)]
        json: bool,
        #[arg(long, requires = "json")]
        brief: bool,
    },
    /// Benchmark search latency and ranking stability (public tier)
    Bench {
        /// Query file; defaults to the built-in bench/queries.toml.
        #[arg(long)]
        queries: Option<PathBuf>,
        #[arg(long, default_value_t = 3)]
        repeat: usize,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Search with `detail: true` (full passages and titles).
        #[arg(long)]
        detail: bool,
    },
    /// Summarize MCP query log usage
    Usage {
        #[arg(long, default_value_t = 30)]
        days: u64,
        #[arg(long)]
        json: bool,
    },
    /// Recall evaluation on an indexed fixture (test-only)
    #[cfg(feature = "eval")]
    #[command(hide = true)]
    EvalRecall {
        #[arg(long)]
        queries: PathBuf,
    },
    /// Print build-time store paths
    #[command(hide = true)]
    Paths,
}

fn config_path(given: Option<PathBuf>) -> Result<PathBuf, ExitCode> {
    given
        .map(Ok)
        .unwrap_or_else(llm_index::config::default_path)
        .map_err(|error| {
            eprintln!("{error}");
            ExitCode::from(2)
        })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if matches!(cli.command, Command::Paths) {
        println!("pdfium={}", llm_index::pdfium_lib());
        println!("model={}", llm_index::model_dir());
        return ExitCode::SUCCESS;
    }
    if let Command::Worker { role, root } = cli.command {
        let role = match role {
            WorkerRole::Scan => "scan",
            WorkerRole::Extract => "extract",
            WorkerRole::Watch => "watch",
            WorkerRole::Validate => "validate",
            WorkerRole::SelftestScan => "selftest-scan",
            WorkerRole::SelftestExtract => "selftest-extract",
        };
        let config = match config_path(cli.config) {
            Ok(path) => path,
            Err(code) => return code,
        };
        return match llm_index::worker::run(&config, role, root.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::from(2)
            }
        };
    }
    if let Command::Index { self_test } = cli.command {
        let config = match config_path(cli.config) {
            Ok(path) => path,
            Err(code) => return code,
        };
        let result = if self_test {
            llm_index::index::self_test(&config)
        } else {
            llm_index::index::run(&config)
        };
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::from(2)
            }
        };
    }
    let config = match config_path(cli.config) {
        Ok(path) => path,
        Err(code) => return code,
    };
    #[cfg(feature = "eval")]
    if let Command::EvalRecall { queries } = &cli.command {
        return match llm_index::eval::run(&config, queries) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::from(1)
            }
        };
    }
    let result = match cli.command {
        Command::Mcp { tier } => llm_index::mcp::run(&config, matches!(tier, Tier::Public)),
        Command::Status { json, brief } => llm_index::status::run(&config, json, brief),
        Command::Bench {
            queries,
            repeat,
            json,
            baseline,
            detail,
        } => llm_index::bench::run(
            &config,
            queries.as_deref(),
            repeat,
            json,
            baseline.as_deref(),
            detail,
        ),
        Command::Usage { days, json } => llm_index::usage::run(&config, days, json),
        _ => unreachable!(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
