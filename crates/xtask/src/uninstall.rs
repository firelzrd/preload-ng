#![allow(clippy::print_stdout)]

//! `cargo xtask uninstall`.
//!
//! Uninstall removes program files. The learned database is not a program
//! file: it is weeks of observation that nothing in an uninstall has a reason
//! to delete. Removing it is `--purge`, the one place in this tool with an
//! unrecoverable action, so it warns and asks for the literal word.
//!
//! The list of paths is printed before anything is removed, so a surprise is
//! visible before it happens. `--dry-run` prints the same list and removes
//! nothing.

use crate::install::{DEFAULT_PREFIX, PRODUCT, detect_distribution_packages, sha256_of};
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Word `--purge` requires on standard input.
pub const PURGE_CONFIRMATION: &str = "purge";
/// Unrecoverable learned state.
pub const PURGE_STATE_DIR: &str = "/var/lib/preload-ng";
/// System configuration.
pub const PURGE_CONFIG_DIR: &str = "/etc/preload-ng";

/// Options of `cargo xtask uninstall`.
#[derive(Debug, Clone, Default)]
pub struct UninstallOptions {
    pub prefix: PathBuf,
    pub unit_dir: Option<PathBuf>,
    pub user: bool,
    pub dry_run: bool,
    pub purge: bool,
    pub yes: bool,
}

impl UninstallOptions {
    /// Options for a flavour, with the default prefix.
    pub fn new(user: bool) -> Self {
        Self {
            prefix: PathBuf::from(DEFAULT_PREFIX),
            user,
            ..Self::default()
        }
    }
}

/// Default prefix, matching `install`.
pub fn resolve_prefix_default() -> &'static str {
    DEFAULT_PREFIX
}

/// Everything the command may touch, decided before it acts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Targets {
    /// Program files: the binary and the unit file.
    pub remove_files: Vec<PathBuf>,
    /// Drop-in directories (`<unit>.d`).
    pub remove_dirs: Vec<PathBuf>,
    /// Only ever filled by `--purge`, and only ever the two directories below.
    pub purge_dirs: Vec<PathBuf>,
    /// Unit name for `disable --now`.
    pub unit_name: String,
    /// Unit directory, for reporting.
    pub unit_dir: PathBuf,
}

impl Targets {
    /// Every path that will be deleted, files before directories.
    pub fn all_removals(&self) -> Vec<PathBuf> {
        let mut all = self.remove_files.clone();
        all.extend(self.remove_dirs.clone());
        all
    }
}

/// Unit directory for uninstall, mirroring `install`.
pub fn resolve_unit_dir(user: bool, unit_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = unit_dir {
        return dir.to_path_buf();
    }
    if user {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("/etc/systemd/user"));
        config_home.join("systemd").join("user")
    } else {
        PathBuf::from("/etc/systemd/system")
    }
}

/// Resolve every path the command is allowed to touch. Pure function; the
/// fixed lists are pinned in `crates/xtask/tests/uninstall_paths.rs`.
pub fn resolve_targets(prefix: &Path, unit_dir: &Path, user: bool, purge: bool) -> Targets {
    let unit_name = if user {
        "preload-ng@user.service"
    } else {
        "preload-ng.service"
    };
    let mut remove_files = vec![prefix.join("bin").join(PRODUCT), unit_dir.join(unit_name)];
    remove_files.sort();
    remove_files.dedup();
    let remove_dirs = vec![unit_dir.join(format!("{unit_name}.d"))];

    // Only ever these two directories, never a parent of them. `--purge` on a
    // user service is refused in run(): the learned database of the system
    // service is what this deletes, and a user has the normal file tools for
    // their own $HOME.
    let purge_dirs = if purge {
        vec![
            PathBuf::from(PURGE_STATE_DIR),
            PathBuf::from(PURGE_CONFIG_DIR),
        ]
    } else {
        Vec::new()
    };

    Targets {
        remove_files,
        remove_dirs,
        purge_dirs,
        unit_name: unit_name.to_string(),
        unit_dir: unit_dir.to_path_buf(),
    }
}

/// Print the list, then act.
pub fn run(options: &UninstallOptions) -> Result<()> {
    let unit_dir = resolve_unit_dir(options.user, options.unit_dir.as_deref());
    let targets = resolve_targets(&options.prefix, &unit_dir, options.user, options.purge);
    let scope = if options.user {
        "systemctl --user"
    } else {
        "sudo systemctl"
    };
    let unit_file = unit_dir.join(&targets.unit_name);

    println!(
        "cargo xtask uninstall{}",
        if options.dry_run { " (dry run)" } else { "" }
    );
    println!("unit: {}/{}", targets.unit_dir.display(), targets.unit_name);

    println!("\nwill disable, if the unit file exists:");
    if unit_file.is_file() {
        println!("  {scope} disable --now {}", targets.unit_name);
    } else {
        println!("  nothing (no unit file at {})", targets.unit_dir.display());
    }

    println!("\nwill remove:");
    for path in targets.all_removals() {
        let note = if path.is_dir() {
            match std::fs::read_dir(&path) {
                Ok(entries) => format!("directory, {} entry(ies)", entries.count()),
                Err(_) => "directory, not present".to_string(),
            }
        } else if path.is_file() {
            format!(
                "file, sha256 {}",
                sha256_of(path.as_path()).unwrap_or_else(|_| "unreadable".to_string())
            )
        } else {
            "not present".to_string()
        };
        println!("  {}  ({note})", path.display());
    }

    println!("\nkept:");
    println!("  {PURGE_STATE_DIR}   learned database: unrecoverable if deleted");
    println!("  {PURGE_CONFIG_DIR}   your configuration");
    for package in detect_distribution_packages() {
        println!(
            "  package `{}` owns {PRODUCT} ({}); uninstall does not touch packages",
            package.manager, package.line
        );
    }

    if options.purge {
        println!("\n--purge deletes, and this cannot be undone:");
        for dir in &targets.purge_dirs {
            println!("  {}   learned database and configuration", dir.display());
        }
    } else {
        println!("\nno --purge: state and config are kept.");
    }

    if options.dry_run {
        println!("\n--dry-run: nothing was removed and nothing was disabled.");
        return Ok(());
    }

    if options.user && options.purge {
        bail!(
            "--purge with --user is refused: this command deletes {PURGE_STATE_DIR} and \
             {PURGE_CONFIG_DIR}, which belong to the system service. Your own state under \
             $HOME is yours to remove with your own tools."
        );
    }

    if !options.user && !nix::unistd::geteuid().is_root() {
        bail!(
            "not root (euid {}): disabling a system unit and removing files under {} and \
             {} needs root. Re-run with sudo, or use --dry-run to see the list.",
            nix::unistd::geteuid(),
            targets.unit_dir.display(),
            options.prefix.join("bin").display()
        );
    }

    if options.purge && !options.yes {
        ask_purge_confirmation().context("--purge needs the confirmation word")?;
    }

    if unit_file.is_file() {
        let mut command = std::process::Command::new("systemctl");
        if options.user {
            command.arg("--user");
        }
        command.args(["disable", "--now", &targets.unit_name]);
        println!("  running: {scope} disable --now {}", targets.unit_name);
        let status = command
            .status()
            .with_context(|| format!("cannot run {scope} disable --now"))?;
        if !status.success() {
            bail!(
                "{scope} disable --now {} exited with {status}; nothing was removed",
                targets.unit_name
            );
        }
    }

    for path in targets.all_removals() {
        if path.is_dir() {
            println!("  removing directory tree {}", path.display());
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
        } else if path.is_file() {
            println!("  removing {}", path.display());
            std::fs::remove_file(&path)
                .with_context(|| format!("cannot remove {}", path.display()))?;
        }
    }

    if options.purge {
        for dir in &targets.purge_dirs {
            if dir.exists() {
                println!("  purging {}", dir.display());
                std::fs::remove_dir_all(dir)
                    .with_context(|| format!("cannot purge {}", dir.display()))?;
            }
        }
    }

    println!(
        "\nThe unit files in packaging/ are untouched; reinstall with `cargo xtask install{}`.",
        if options.user { " --user" } else { "" }
    );
    Ok(())
}

fn ask_purge_confirmation() -> Result<()> {
    println!(
        "\n--purge deletes the learned database in {PURGE_STATE_DIR}. There is no backup in \
         this tool and no way to restore it: the model is weeks of observation."
    );
    print!("Type `purge` and press enter to continue; anything else aborts: ");
    std::io::stdout().flush().ok();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("cannot read the confirmation from standard input")?;
    if answer.trim() != PURGE_CONFIRMATION {
        bail!(
            "confirmation was {:?}, not {:?}; nothing was deleted",
            answer.trim(),
            PURGE_CONFIRMATION
        );
    }
    Ok(())
}
