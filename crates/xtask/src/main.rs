#![deny(unsafe_code)]

//! Benchmark and verification harness for preload-ng.
//!
//! **Most subcommands drop the page cache, so they need root, and the whole system slows
//! down temporarily while they run.** That is why they are kept out of the normal
//! `cargo test` and are invoked explicitly as `cargo xtask <cmd>`.
//!
//! What each measurement is for:
//!
//! - `verify-residency` — whether each backend really fills the page cache. This is a
//!   correctness check, not a performance comparison.
//! - `bench backends` — once filling is confirmed, compares issue time, CPU and throughput.
//!   Material for judging whether the `auto` choice is sound.
//! - `bench startup` — the **upper bound** prefetching can gain on real application cold
//!   starts.
//! - `bench accuracy` — how much of that upper bound preload-ng's prediction actually gets.
//! - `bench compare` — the difference between two records. Only changes beyond the noise are
//!   called significant.

mod bench;
mod cache;
mod prefetch_harness;
mod report;
mod stats;

use xtask::install::{self, InstallOptions};
use xtask::uninstall::{self, UninstallOptions};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use report::{HostInfo, Report};
use stats::Summary;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Default candidates for measurement. Those that do not accept `--version` are excluded
/// automatically, and the exclusion is recorded in the report.
const DEFAULT_STARTUP_CANDIDATES: &[&str] = &[
    "ls", "grep", "sed", "awk", "python3", "node", "git", "cargo", "rustc", "ffmpeg", "convert",
    "gcc", "clang", "vim", "nano",
];

/// Default corpus for the backend comparison. Without a reasonable total size, a single
/// measurement is too short and gets buried in noise.
/// Workload for the accuracy measurement. The order is the same every round, and it is long
/// enough for Markov to learn the transitions.
const DEFAULT_ACCURACY_APPS: &[&str] = &["git", "grep", "sed", "awk", "python3", "node"];

const DEFAULT_CORPUS_DIRS: &[&str] = &["/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib"];

#[derive(Parser)]
#[command(about, long_about, version)]
struct Cli {
    /// Where to store benchmark result files.
    #[arg(long, default_value = "bench/results", global = true)]
    results_dir: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run fmt + clippy + tests. Needs no root and is safe to run any time.
    Gate,

    /// Install the binary and the systemd unit. Writes files; enables nothing.
    ///
    /// The plan is printed first. `--dry-run` writes nothing, `--force` is
    /// needed to overwrite a newer or unrecognisable installation, and
    /// `systemctl enable` / `start` are never run (docs/packaging.md).
    Install {
        /// Install prefix. Default /usr/local, so the binary is /usr/local/bin/preload-ng.
        #[arg(long, value_name = "PREFIX")]
        prefix: Option<PathBuf>,
        /// Unit directory. Default /etc/systemd/system, $XDG_CONFIG_HOME/systemd/user with --user.
        #[arg(long, value_name = "DIR")]
        unit_dir: Option<PathBuf>,
        /// Install the user service (packaging/preload-ng@user.service) instead of the system unit.
        #[arg(long)]
        user: bool,
        /// Print every decision and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Allow overwriting a newer, equal-version-different-build, or unrecognisable installation.
        #[arg(long)]
        force: bool,
    },

    /// Remove the binary, the unit file and its drop-ins. Keeps state and config.
    ///
    /// The removal list is printed first. `--purge` additionally deletes the
    /// learned database, which cannot be restored, and asks for the word
    /// `purge` (`--yes` skips the prompt).
    Uninstall {
        /// Prefix the binary was installed into. Default /usr/local.
        #[arg(long, value_name = "PREFIX")]
        prefix: Option<PathBuf>,
        /// Unit directory. Default /etc/systemd/system, $XDG_CONFIG_HOME/systemd/user with --user.
        #[arg(long, value_name = "DIR")]
        unit_dir: Option<PathBuf>,
        /// Uninstall the user service.
        #[arg(long)]
        user: bool,
        /// Print the removal list and remove nothing.
        #[arg(long)]
        dry_run: bool,
        /// Also delete /var/lib/preload-ng and /etc/preload-ng (UNRECOVERABLE).
        #[arg(long)]
        purge: bool,
        /// Skip the `purge` confirmation word (with --purge).
        #[arg(long)]
        yes: bool,
    },

    /// Check that every prefetch backend actually makes pages resident.
    ///
    /// Needs root (drops the page cache).
    VerifyResidency {
        /// Number of files to use from the corpus.
        #[arg(long, default_value_t = 40)]
        files: usize,
        #[arg(long, default_value_t = 1)]
        concurrency: usize,
    },

    /// Report page-cache residency for the given files.
    ///
    /// A diagnostic, not a benchmark. Useful for answering "why did the cold
    /// assertion fail?" without guessing. Needs no root.
    Residency {
        /// Files to inspect. With `--closure`, each is treated as a binary and
        /// its shared-library closure is inspected instead.
        paths: Vec<PathBuf>,
        /// Expand each path into its ldd closure.
        #[arg(long)]
        closure: bool,
        /// Drop the page cache first (needs root).
        #[arg(long)]
        drop_caches: bool,
    },

    #[command(subcommand)]
    Bench(BenchCommands),
}

#[derive(Subcommand)]
enum BenchCommands {
    /// Compare prefetch backends on throughput, CPU, and residency.
    ///
    /// Needs root (drops the page cache).
    Backends {
        #[arg(long, default_value_t = 3)]
        trials: usize,
        #[arg(long, default_value_t = 60)]
        files: usize,
        #[arg(long, default_value_t = 1)]
        concurrency: usize,
    },

    /// Measure real application cold-start cost with and without preheating.
    ///
    /// Needs root (drops the page cache).
    Startup {
        #[arg(long, default_value_t = 5)]
        trials: usize,
        #[arg(long, default_value_t = 1)]
        concurrency: usize,
        /// Binaries to measure. Defaults to a probe of common tools.
        #[arg(long)]
        target: Vec<String>,
    },

    /// Measure the prediction accuracy learning curve on a synthetic workload.
    ///
    /// Starts an isolated daemon with its own state DB and socket, runs a fixed
    /// application sequence repeatedly, and samples precision/recall each round.
    /// Needs root (the daemon needs fanotify to observe file opens at all).
    ///
    /// The absolute numbers describe a repeating synthetic sequence and are
    /// easier to predict than real use. Compare runs against each other; do not
    /// read the values as "preload-ng is N% accurate".
    Accuracy {
        #[arg(long, default_value_t = 12)]
        rounds: usize,
        /// Daemon cycle length. Short so that every round contains a tick.
        #[arg(long, default_value_t = 5)]
        cycle: u64,
        /// Applications to cycle through. Defaults to a probe of common tools.
        #[arg(long)]
        app: Vec<String>,
        /// Path to the preload-ng binary under test.
        #[arg(long, default_value = "target/release/cli")]
        daemon: PathBuf,
        /// A predictor plugin to use instead of the built-in Markov chain.
        #[arg(long)]
        predictor: Option<PathBuf>,
        /// An argument for the predictor plugin (repeat for several).
        #[arg(long = "predictor-arg", allow_hyphen_values = true)]
        predictor_args: Vec<String>,
    },

    /// Diff two saved result files.
    ///
    /// Needs no root.
    Compare { before: PathBuf, after: PathBuf },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Gate => gate(),
        Commands::Install {
            prefix,
            unit_dir,
            user,
            dry_run,
            force,
        } => install::run(&InstallOptions {
            prefix: prefix.unwrap_or_else(|| PathBuf::from(install::DEFAULT_PREFIX)),
            unit_dir,
            user,
            dry_run,
            force,
            ..InstallOptions::default()
        }),
        Commands::Uninstall {
            prefix,
            unit_dir,
            user,
            dry_run,
            purge,
            yes,
        } => uninstall::run(&UninstallOptions {
            prefix: prefix.unwrap_or_else(|| PathBuf::from(uninstall::resolve_prefix_default())),
            unit_dir,
            user,
            dry_run,
            purge,
            yes,
        }),
        Commands::VerifyResidency { files, concurrency } => {
            verify_residency(files, concurrency).await
        }
        Commands::Bench(BenchCommands::Backends {
            trials,
            files,
            concurrency,
        }) => bench_backends(trials, files, concurrency, &cli.results_dir).await,
        Commands::Bench(BenchCommands::Startup {
            trials,
            concurrency,
            target,
        }) => bench_startup(trials, concurrency, &target, &cli.results_dir).await,
        Commands::Residency {
            paths,
            closure,
            drop_caches,
        } => residency(&paths, closure, drop_caches),
        Commands::Bench(BenchCommands::Accuracy {
            rounds,
            cycle,
            app,
            daemon,
            predictor,
            predictor_args,
        }) => bench_accuracy(
            rounds,
            cycle,
            &app,
            &daemon,
            predictor.as_deref().map(|p| (p, predictor_args.as_slice())),
            &cli.results_dir,
        ),
        Commands::Bench(BenchCommands::Compare { before, after }) => compare(&before, &after),
    }
}

fn residency(paths: &[PathBuf], expand_closure: bool, drop_first: bool) -> Result<()> {
    if paths.is_empty() {
        bail!("give at least one path");
    }

    let mut targets = Vec::new();
    for path in paths {
        if expand_closure {
            targets.extend(prefetch_harness::shared_object_closure(path)?);
        } else {
            targets.push(path.clone());
        }
    }
    targets.sort();
    targets.dedup();

    if drop_first {
        cache::drop_caches()?;
    }

    println!("{:>8} {:>12}  path", "resident", "size");
    println!("{}", "-".repeat(78));
    for target in &targets {
        match cache::residency_pages(target) {
            Ok((resident, total)) => {
                let pct = if total == 0 {
                    100.0
                } else {
                    resident as f64 / total as f64 * 100.0
                };
                println!(
                    "{pct:7.1}% {:>11} KiB  {}",
                    total * cache::page_size() / 1024,
                    target.display()
                );
            }
            Err(err) => println!("{:>8} {:>12}  {}: {err}", "err", "", target.display()),
        }
    }

    let overall = cache::weighted_residency(&targets)?;
    println!("\nweighted overall: {:.1}%", overall * 100.0);
    Ok(())
}

fn gate() -> Result<()> {
    for (label, args) in [
        ("fmt", vec!["fmt", "--check", "--all"]),
        (
            "clippy",
            vec![
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ),
        ("test", vec!["test", "--workspace", "--all-features"]),
    ] {
        println!("== {label} ==");
        let status = std::process::Command::new(env!("CARGO"))
            .args(&args)
            .status()
            .with_context(|| format!("failed to run cargo {label}"))?;
        if !status.success() {
            bail!("cargo {label} failed with {status}");
        }
    }
    println!("\ngate passed");
    Ok(())
}

async fn verify_residency(files: usize, concurrency: usize) -> Result<()> {
    let corpus = collect_corpus(files)?;
    println!(
        "verifying {} backends against {} files\n",
        prefetch_harness::BENCHMARKED_BACKENDS.len(),
        corpus.len()
    );

    let results = bench::residency::run(&corpus, concurrency).await?;
    print!("{}", bench::residency::render(&results));
    bench::residency::verdict(&results)
}

async fn bench_backends(
    trials: usize,
    files: usize,
    concurrency: usize,
    results_dir: &std::path::Path,
) -> Result<()> {
    let corpus = collect_corpus(files)?;
    println!("comparing backends over {} files\n", corpus.len());

    let measurements = bench::backends::run(&corpus, trials, concurrency).await?;
    print!("{}", bench::backends::render(&measurements));

    let mut metrics = BTreeMap::new();
    for m in &measurements {
        metrics.insert(format!("{}.issue_secs", m.backend), m.issue_secs);
        metrics.insert(format!("{}.residency", m.backend), m.residency);
        metrics.insert(format!("{}.cpu_secs", m.backend), m.cpu_secs);
        metrics.insert(format!("{}.mib_per_sec", m.backend), m.issue_mbps);
    }

    let mut notes = vec![format!("corpus: {} files", corpus.len())];
    match bench::backends::recommended(&measurements) {
        Some(best) => notes.push(format!("fastest usable backend: {}", best.backend)),
        None => notes.push("no backend filled the page cache".to_string()),
    }

    let path = save(results_dir, "backends", metrics, notes)?;
    println!("\nsaved to {}", path.display());
    Ok(())
}

async fn bench_startup(
    trials: usize,
    concurrency: usize,
    requested: &[String],
    results_dir: &std::path::Path,
) -> Result<()> {
    let (targets, skipped) = if requested.is_empty() {
        bench::startup::discover(DEFAULT_STARTUP_CANDIDATES)
    } else {
        let names: Vec<&str> = requested.iter().map(String::as_str).collect();
        bench::startup::discover(&names)
    };

    // Silently dropping exclusions makes it impossible to tell later what was measured.
    for reason in &skipped {
        println!("skipped {reason}");
    }
    if targets.is_empty() {
        bail!(
            "no measurable targets. Every candidate was skipped; see the lines above. \
             Pass --target NAME for a binary that exits quickly under --version."
        );
    }
    println!(
        "\nmeasuring {} targets, {trials} trials each\n",
        targets.len()
    );

    let results = bench::startup::run(&targets, trials, concurrency).await?;
    print!("{}", bench::startup::render(&results));

    let mut metrics = BTreeMap::new();
    for r in &results {
        metrics.insert(format!("{}.cold_wall_secs", r.name), r.cold_wall);
        metrics.insert(format!("{}.preheated_wall_secs", r.name), r.preheated_wall);
        metrics.insert(format!("{}.cold_majflt", r.name), r.cold_majflt);
        metrics.insert(format!("{}.preheated_majflt", r.name), r.preheated_majflt);
    }

    let mut notes: Vec<String> = skipped.iter().map(|s| format!("skipped {s}")).collect();
    notes.push(
        "preheated = binary + full ldd closure warmed with readahead. This is the ceiling \
         prefetching can buy, not preload-ng's prediction accuracy."
            .to_string(),
    );

    let path = save(results_dir, "startup", metrics, notes)?;
    println!("\nsaved to {}", path.display());
    Ok(())
}

fn bench_accuracy(
    rounds: usize,
    cycle: u64,
    requested: &[String],
    daemon: &std::path::Path,
    predictor: Option<(&std::path::Path, &[String])>,
    results_dir: &std::path::Path,
) -> Result<()> {
    if !daemon.exists() {
        bail!(
            "{} does not exist. Build it first: cargo build --release",
            daemon.display()
        );
    }

    let names: Vec<&str> = if requested.is_empty() {
        DEFAULT_ACCURACY_APPS.to_vec()
    } else {
        requested.iter().map(String::as_str).collect()
    };
    let (targets, skipped) = bench::startup::discover(&names);
    for reason in &skipped {
        println!("skipped {reason}");
    }
    if targets.is_empty() {
        bail!("no runnable applications for the workload");
    }

    let dir = tempfile::tempdir().context("failed to create a temporary directory")?;
    let config = bench::accuracy::write_config(dir.path(), cycle, predictor)?;
    let socket = dir.path().join("status.sock");

    println!(
        "\nrunning {rounds} rounds over {} applications (cycle {cycle}s)\n",
        targets.len()
    );

    let outcome = bench::accuracy::run(&bench::accuracy::Options {
        daemon: daemon.to_path_buf(),
        config,
        socket,
        rounds,
        apps: targets.iter().map(|t| t.binary.clone()).collect(),
        // **Wait for two cycles.** One cycle plus one second is not enough.
        //
        // On the tick right after an app exits, the open observed by fanotify gets that exe
        // recorded as "running". A running exe scores 0 (on the assumption that it is
        // already in memory), so its maps are not candidates. Only on the next tick is it
        // known to have "stopped", and only then does it become something to warm.
        //
        // Waiting only one cycle does not fit that second tick between rounds. The next
        // round would start without giving the model a chance to predict, and we would be
        // measuring "no opportunity to predict" instead of "predictions miss".
        settle: std::time::Duration::from_secs(cycle * 2 + 1),
    })?;

    print!("{}", bench::accuracy::render(&outcome));

    let mut metrics = BTreeMap::new();
    if let Some(s) = outcome.precision_summary() {
        metrics.insert("precision".to_string(), s);
    }
    if let Some(s) = outcome.recall_summary() {
        metrics.insert("recall".to_string(), s);
    }
    if let Some(s) = outcome.tick_summary() {
        metrics.insert("tick_millis".to_string(), s);
    }

    let mut notes = outcome.notes.clone();
    notes.push(format!(
        "workload: {} apps x {rounds} rounds, cycle {cycle}s",
        targets.len()
    ));
    notes.push(
        "Synthetic repeating sequence: easier to predict than real use. Use for \
         before/after comparison, not as an absolute accuracy figure."
            .to_string(),
    );

    let path = save(results_dir, "accuracy", metrics, notes)?;
    println!("\nsaved to {}", path.display());
    Ok(())
}

fn compare(before: &std::path::Path, after: &std::path::Path) -> Result<()> {
    let before = Report::load(before)?;
    let after = Report::load(after)?;
    let comparison = report::compare(&before, &after);
    print!("{}", report::render_comparison(&comparison));
    Ok(())
}

fn save(
    dir: &std::path::Path,
    kind: &str,
    metrics: BTreeMap<String, Summary>,
    notes: Vec<String>,
) -> Result<PathBuf> {
    let report = Report {
        kind: kind.to_string(),
        timestamp: timestamp(),
        git_describe: git_describe(),
        host: HostInfo::collect(),
        metrics,
        notes,
    };
    report.save(dir)
}

fn timestamp() -> String {
    let output = std::process::Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => "unknown-time".to_string(),
    }
}

fn git_describe() -> String {
    let output = std::process::Command::new("git")
        .args(["describe", "--always", "--dirty"])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => "unknown".to_string(),
    }
}

/// Collects the corpus for the backend comparison.
///
/// The `limit` largest files from the shared library directories. With only small files, a
/// single measurement is too short and gets buried in noise.
fn collect_corpus(limit: usize) -> Result<Vec<PathBuf>> {
    let mut candidates: Vec<(u64, PathBuf)> = Vec::new();

    for dir in DEFAULT_CORPUS_DIRS {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            // Symbolic links are excluded because they would be counted twice with their
            // targets.
            if !meta.is_file() || meta.len() < 256 * 1024 {
                continue;
            }
            candidates.push((meta.len(), path));
        }
    }

    if candidates.is_empty() {
        bail!(
            "found no shared libraries over 256 KiB in {DEFAULT_CORPUS_DIRS:?}. \
             The backend benchmarks need a corpus large enough that one run is not \
             dominated by measurement noise."
        );
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.truncate(limit);
    Ok(candidates.into_iter().map(|(_, path)| path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_is_sorted_largest_first_and_bounded() {
        let corpus = collect_corpus(5).expect("this host has shared libraries");
        assert!(corpus.len() <= 5);
        assert!(!corpus.is_empty());

        let sizes: Vec<u64> = corpus
            .iter()
            .map(|p| std::fs::metadata(p).unwrap().len())
            .collect();
        let mut sorted = sizes.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(sizes, sorted, "largest first");
        assert!(
            sizes.iter().all(|&s| s >= 256 * 1024),
            "files that are too small get buried in noise and are left out: {sizes:?}"
        );
    }

    #[test]
    fn corpus_entries_are_distinct() {
        let corpus = collect_corpus(20).unwrap();
        let unique: std::collections::HashSet<_> = corpus.iter().collect();
        assert_eq!(
            unique.len(),
            corpus.len(),
            "the same file is not counted twice"
        );
    }

    #[test]
    fn timestamp_is_iso8601_utc() {
        let ts = timestamp();
        assert_ne!(
            ts, "unknown-time",
            "an environment where date is unavailable"
        );
        assert!(ts.ends_with('Z'), "{ts}");
        assert_eq!(ts.len(), 20, "{ts}");
    }

    #[test]
    fn git_describe_returns_something() {
        // Assumes it runs inside the repository.
        assert_ne!(
            git_describe(),
            "",
            "an empty string breaks the saved file name"
        );
    }
}
