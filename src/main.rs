mod serve;

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::Path;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use ox_core::RewriteInput;
use ox_dataflow::DataflowInput;

#[derive(Parser)]
#[command(
    name = "ox-codes",
    version,
    about = "Local code analysis and HTTP search"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start HTTP server
    Serve {
        #[arg(long, env = "PORT", default_value = "8902")]
        port: u16,
    },
    /// Report dead stores, unused variables and cross-file reads as JSON
    Analyze {
        #[arg(short = 'l', long, value_parser = ["go", "python"])]
        language: String,
        #[command(flatten)]
        scan: Scan,
    },
    /// Preview structural edits as JSON with unified diffs. Never writes files
    Rewrite {
        #[arg(short = 'l', long)]
        language: String,
        /// Structural pattern, e.g. 'print($X)'
        #[arg(short, long)]
        pattern: String,
        /// Replacement template, e.g. 'log($X)'
        #[arg(short, long)]
        rewrite: String,
        #[command(flatten)]
        scan: Scan,
    },
    /// Show version
    Version,
}

#[derive(Args)]
struct Scan {
    /// Directory to scan
    #[arg(default_value = ".", value_parser = directory)]
    root: String,
    /// Include only paths matching this glob
    #[arg(long)]
    file_glob: Option<String>,
    /// Exclude paths matching this glob
    #[arg(long)]
    exclude_glob: Option<String>,
    /// Limit files walked, subject to the HTTP API ceiling
    #[arg(long)]
    max_files: Option<NonZeroUsize>,
    /// Finding budget for analysis or match budget checked after each file for rewrite
    #[arg(long)]
    max_results: Option<NonZeroUsize>,
}

fn directory(value: &str) -> Result<String> {
    let path = Path::new(value)
        .canonicalize()
        .with_context(|| format!("cannot resolve {value}"))?;
    // A failed walk must not look like a successful scan with zero findings.
    path.read_dir()
        .with_context(|| format!("cannot read directory {value}"))?;
    path.into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("directory path is not UTF-8"))
}

impl Commands {
    fn run(self, mut out: impl Write) -> Result<()> {
        match self {
            Self::Serve { port } => return start_server(port),
            Self::Version => writeln!(out, "ox-codes {}", env!("CARGO_PKG_VERSION"))?,
            Self::Analyze { language, scan } => {
                let response = ox_server::analyze_once(DataflowInput {
                    root: scan.root,
                    language,
                    file_glob: scan.file_glob,
                    exclude_glob: scan.exclude_glob,
                    max_files: Some(
                        scan.max_files
                            .map_or(ox_dataflow::types::DEFAULT_MAX_FILES, NonZeroUsize::get),
                    ),
                    max_results: scan
                        .max_results
                        .map_or_else(ox_dataflow::types::default_max_results, NonZeroUsize::get),
                })?;
                serde_json::to_writer(&mut out, &response)?;
                writeln!(out)?;
            }
            Self::Rewrite {
                language,
                pattern,
                rewrite,
                scan,
            } => {
                let input = RewriteInput {
                    root: scan.root,
                    language,
                    pattern,
                    rewrite,
                    file_glob: scan.file_glob,
                    exclude_glob: scan.exclude_glob,
                    max_files: ox_server::clamp_max_files(Some(
                        scan.max_files
                            .map_or(ox_core::walk::DEFAULT_FILE_COUNT_CAP, NonZeroUsize::get),
                    )),
                    max_results: scan
                        .max_results
                        .map_or_else(ox_core::types::default_max_results, NonZeroUsize::get),
                    apply: false,
                };
                let response = ox_core::rewrite::rewrite(input)?;
                serde_json::to_writer(&mut out, &response)?;
                writeln!(out)?;
            }
        }
        Ok(())
    }
}

#[tokio::main]
async fn start_server(port: u16) -> Result<()> {
    tracing_subscriber::fmt::init();
    serve::run(port).await
}

fn main() -> Result<()> {
    Cli::parse().command.run(io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;
    use tempfile::tempdir;

    fn run(root: &Path, args: &[&str]) -> Value {
        let cli = Cli::try_parse_from(
            std::iter::once("ox-codes")
                .chain(args.iter().copied())
                .chain([root.to_str().unwrap()]),
        )
        .unwrap();
        let mut out = Vec::new();
        cli.command.run(&mut out).unwrap();
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn analyze_reports_go_readers_and_incomplete_scans() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.go"), "package p\nvar value int\n").unwrap();
        fs::write(
            root.join("b.go"),
            "package p\nfunc get() int { return value }\n",
        )
        .unwrap();
        let full = run(root, &["analyze", "-l", "go"]);
        let var = &full["package_variables"][0];
        assert_eq!(var["status"], "cross_file");
        assert_eq!(var["readers"][0]["file"], "b.go");
        assert_eq!(full["is_hit"], false);

        let limited = run(root, &["analyze", "-l", "go", "--max-files", "1"]);
        assert_eq!(limited["files_analyzed"], 1);
        assert_eq!(limited["files_truncated"], true);
        assert_eq!(limited["package_variables_truncated"], true);
        assert_eq!(limited["package_variables"][0]["status"], "partial");
    }

    #[test]
    fn analyze_distinguishes_python_import_from_unused_local() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("settings.py"),
            "value = 1\ndef f():\n    value = 2\n",
        )
        .unwrap();
        fs::write(
            root.join("view.py"),
            "from settings import value as n\nprint(n)\n",
        )
        .unwrap();
        let json = run(root, &["analyze", "--language", "python"]);
        assert_eq!(
            json["package_variables"][0]["readers"][0]["file"],
            "view.py"
        );
        // Constant values are also findings, including for the imported binding.
        let warnings: Vec<_> = json["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["severity"] == "warning")
            .collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0]["file"], "settings.py");
        assert_eq!(warnings[0]["variable"], "value");
        assert_eq!(warnings[0]["kind"], "dead_store");
        assert_eq!(warnings[0]["span"]["start_line"], 3);
    }

    #[test]
    fn rewrite_returns_only_selected_diffs_and_preserves_sources() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let source = "print(value)\n";
        for name in ["a.py", "b.py", "c.py"] {
            fs::write(root.join(name), source).unwrap();
        }
        let args = [
            "rewrite",
            "-l",
            "python",
            "-p",
            "print($X)",
            "-r",
            "log($X)",
            "--file-glob",
            "{a,b}.py",
            "--exclude-glob",
            "b.py",
        ];
        let json = run(root, &args);
        assert_eq!(json["total_matches"], 1);
        assert_eq!(json["files"][0]["file"], "a.py");
        let diff = json["files"][0]["diff"].as_str().unwrap();
        assert!(diff.contains("-print(value)\n+log(value)"));
        assert_eq!(fs::read_to_string(root.join("a.py")).unwrap(), source);
        assert!(
            Cli::try_parse_from(["ox-codes"].into_iter().chain(args).chain(["--apply"])).is_err()
        );
    }

    #[test]
    fn invalid_inputs_cannot_produce_empty_success() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("code.go");
        fs::write(&file, "").unwrap();
        assert!(
            Cli::try_parse_from(["ox-codes", "analyze", "-l", "go", file.to_str().unwrap()])
                .is_err()
        );
        assert!(Cli::try_parse_from(["ox-codes", "analyze", "-l", "rust"]).is_err());
        assert!(
            Cli::try_parse_from(["ox-codes", "analyze", "-l", "go", "--max-results", "0"]).is_err()
        );
        let cli =
            Cli::try_parse_from(["ox-codes", "analyze", "-l", "go", "--file-glob", "["]).unwrap();
        let mut out = Vec::new();
        assert!(cli.command.run(&mut out).is_err());
        assert!(out.is_empty());
    }
}
