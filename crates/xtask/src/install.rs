#![allow(clippy::print_stdout)]

//! `cargo xtask install`.
//!
//! Order of checks is the order a user needs the answers in: can a unit be
//! installed here at all, is there something to install, is it safe to
//! overwrite what is already there, is a distribution package in the way, and
//! only then which paths are written. Everything is printed before it is
//! written, and `--dry-run` writes nothing at all.
//!
//! Deliberately NOT done: `systemctl enable`, `systemctl start`, and any
//! `dpkg`/`pacman` operation. Installing a file is not the same as deciding to
//! run a root daemon with fanotify on ones filesystem; that is the operators
//! call, so the command ends by printing the commands to run.

use crate::packaging;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Product name as it appears in `--version` and in the installed file name.
pub const PRODUCT: &str = "preload-ng";
/// Default install prefix; `--prefix` overrides it.
pub const DEFAULT_PREFIX: &str = "/usr/local";
/// System unit directory: an administrator's directory, not the packaging one.
pub const SYSTEM_UNIT_DIR: &str = "/etc/systemd/system";
/// Distribution unit directory, detected and mentioned, never written to.
pub const VENDOR_UNIT_DIR: &str = "/usr/lib/systemd/system";
/// Learned state (unrecoverable data).
pub const STATE_DIR: &str = "/var/lib/preload-ng";
/// System configuration.
pub const CONFIG_DIR: &str = "/etc/preload-ng";
/// Relative path of the example config inside the repository.
pub const EXAMPLE_CONFIG: &str = "docs/config.example.toml";

/// Options of `cargo xtask install`.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub prefix: PathBuf,
    pub unit_dir: Option<PathBuf>,
    pub user: bool,
    pub dry_run: bool,
    pub force: bool,
    /// Repository root (where `target/release/cli` and `packaging/` live).
    pub repo_root: PathBuf,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            prefix: PathBuf::from(DEFAULT_PREFIX),
            unit_dir: None,
            user: false,
            dry_run: false,
            force: false,
            repo_root: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."),
        }
    }
}

/// What the install will do, decided before anything is written.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub lines: Vec<String>,
    pub writes: Vec<(PathBuf, PathBuf, String)>,
    pub creates_dir: Vec<PathBuf>,
}

impl Plan {
    fn note(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    fn write(&mut self, from: PathBuf, to: PathBuf, note: impl Into<String>) {
        self.writes.push((from, to, note.into()));
    }

    fn create_dir(&mut self, dir: PathBuf) {
        if !self.creates_dir.contains(&dir) {
            self.creates_dir.push(dir);
        }
    }
}

/// Version triple parsed out of a `--version` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Parse a version out of a `--version` line.
///
/// Accepts `preload-ng 0.3.5`, `0.3.5`, `cli 0.3.4`, and a trailing suffix
/// like `-dirty`. Anything that is not three dot-separated numbers is `None`,
/// which callers must treat as "unknown", never as "old".
pub fn parse_version(text: &str) -> Option<Version> {
    let token = text
        .split_whitespace()
        .rev()
        .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let core = token.split(['-', '+']).next().unwrap_or(token);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version(major, minor, patch))
}

/// Compare two version triples.
pub fn compare_versions(a: Version, b: Version) -> Ordering {
    a.cmp(&b)
}

/// The binary part of an existing installation.
#[derive(Debug, Clone)]
pub struct ExistingBinary {
    pub path: PathBuf,
    pub sha256: String,
    pub version: Option<Version>,
}

/// Decision about the binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryDecision {
    /// Nothing to do: identical sha256.
    UpToDate,
    /// New file, no guard applies.
    Install,
    /// Overwrite allowed because `--force` was given.
    InstallForced,
    /// Refuse without `--force`. The string says what to do about it.
    Refuse(String),
}

/// Decide what to do with the binary. Pure function, unit tested in
/// `crates/xtask/tests/version_guard.rs`.
pub fn decide_binary(
    existing: Option<&ExistingBinary>,
    new_sha256: &str,
    new_version: Version,
    force: bool,
) -> BinaryDecision {
    let Some(existing) = existing else {
        return BinaryDecision::Install;
    };

    if existing.sha256 == new_sha256 {
        return BinaryDecision::UpToDate;
    }

    let refusal = |why: String| {
        if force {
            BinaryDecision::InstallForced
        } else {
            BinaryDecision::Refuse(why)
        }
    };

    let Some(existing_version) = existing.version else {
        return refusal(format!(
            "cannot read a version from {} (`--version` did not print a version); \
             refusing to overwrite a binary we cannot identify. Check it with \
             `{PRODUCT} --version` and re-run with `--force` if you are sure.",
            existing.path.display()
        ));
    };

    match compare_versions(existing_version, new_version) {
        Ordering::Greater => refusal(format!(
            "{} is version {existing_version} and the build to install is {new_version}: \
             that is a downgrade, and the older binary cannot read the newer state \
             database. Install the matching source, or re-run with `--force`.",
            existing.path.display()
        )),
        Ordering::Equal => refusal(format!(
            "{} has the same version {existing_version} but a different sha256 \
             ({} != {new_sha256}): it is a different build of the same version, and \
             neither is newer than the other. Re-run with `--force` to overwrite it.",
            existing.path.display(),
            existing.sha256
        )),
        Ordering::Less => BinaryDecision::Install,
    }
}

/// sha256 of a file, hex.
pub fn sha256_of(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("cannot read {} for sha256", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// `--version` of a binary, as parsed version plus the raw line.
pub fn read_version(path: &Path) -> Result<(Option<Version>, String)> {
    let output = std::process::Command::new(path)
        .arg("--version")
        .output()
        .with_context(|| format!("cannot run {} --version", path.display()))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        bail!(
            "{} --version exited with {}: {text}",
            path.display(),
            output.status
        );
    }
    Ok((parse_version(&text), text))
}

/// Is systemd the init system here?
pub fn systemd_present(user: bool) -> bool {
    if user {
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let Some(dir) = runtime_dir.filter(|p| p.is_absolute()) else {
            return false;
        };
        dir.join("systemd").is_dir()
    } else {
        Path::new("/run/systemd/system").is_dir()
    }
}

/// Where the unit file goes.
pub fn resolve_unit_dir(options: &InstallOptions) -> PathBuf {
    if let Some(dir) = &options.unit_dir {
        return dir.clone();
    }
    if options.user {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("/etc/systemd/user"));
        return config_home.join("systemd").join("user");
    }
    PathBuf::from(SYSTEM_UNIT_DIR)
}

/// A distribution package that already owns the name.
#[derive(Debug, Clone)]
pub struct ForeignPackage {
    pub manager: &'static str,
    pub line: String,
}

/// Ask the package managers, without changing anything.
pub fn detect_distribution_packages() -> Vec<ForeignPackage> {
    let mut found = Vec::new();
    for (manager, args) in [
        ("dpkg", vec!["-s", PRODUCT]),
        ("pacman", vec!["-Qi", PRODUCT]),
    ] {
        let Ok(output) = std::process::Command::new(manager).args(&args).output() else {
            continue;
        };
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            found.push(ForeignPackage {
                manager,
                line: text,
            });
        }
    }
    found
}

/// Does `state_path` appear in the config that the service will read?
pub fn config_sets_state_path(paths: &[PathBuf]) -> Option<bool> {
    let existing: Vec<PathBuf> = paths.iter().filter(|p| p.exists()).cloned().collect();
    if existing.is_empty() {
        return None;
    }
    match config::Config::load_multiple(&existing) {
        Ok(config) => Some(config.persistence.state_path.is_some()),
        Err(_) => None,
    }
}

/// User-level state database from the XDG rules the daemon uses.
pub fn user_default_state_db() -> Option<PathBuf> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(cache.join(PRODUCT).join("state.db"))
}

/// Build the plan. Writes nothing.
pub fn plan(options: &InstallOptions) -> Result<Plan> {
    let mut plan = Plan::default();

    // 1. Can a systemd unit be installed on this system at all?
    if !systemd_present(options.user) {
        let kind = if options.user { "user" } else { "system" };
        bail!(
            "no systemd {kind} instance detected (/run/systemd/system, \
             $XDG_RUNTIME_DIR/systemd). A unit cannot be installed. \
             Go to {}/packaging.md for the manual (no-systemd) procedure \
             and run the daemon by hand.",
            "docs"
        );
    }
    plan.note(format!(
        "systemd: detected ({})",
        if options.user {
            "user instance"
        } else {
            "/run/systemd/system"
        }
    ));

    // 2. There must be a built binary. Building it is not done here: a daemon
    //    that drops caches and marks filesystems must be built on purpose.
    let built = options.repo_root.join("target/release/cli");
    if !built.is_file() {
        bail!(
            "no prebuilt binary at {}. Build it first: `cargo build --release -p cli`. \
             The installed file is named {PRODUCT}; the crate is named `cli`.",
            built.display()
        );
    }
    plan.note(format!("binary: {} (built)", built.display()));

    let (new_version, version_line) = read_version(&built)?;
    let new_version = new_version.unwrap_or(Version(0, 0, 0));
    plan.note(format!("built version: {version_line}"));

    // 3. Existing installation and the downgrade guard.
    let binary_dest = options.prefix.join("bin").join(PRODUCT);
    let existing = if binary_dest.is_file() {
        let sha = sha256_of(&binary_dest)?;
        let (version, raw) = read_version(&binary_dest).unwrap_or((None, String::new()));
        plan.note(format!("existing --version: {raw}"));
        Some(ExistingBinary {
            path: binary_dest.clone(),
            sha256: sha,
            version,
        })
    } else {
        None
    };

    let new_sha = sha256_of(&built)?;
    plan.note(format!("built sha256: {new_sha}"));
    if let Some(existing) = &existing {
        plan.note(format!(
            "existing {}: sha256 {} version {}",
            existing.path.display(),
            existing.sha256,
            existing
                .version
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        ));
    }

    match decide_binary(existing.as_ref(), &new_sha, new_version, options.force) {
        BinaryDecision::UpToDate => {
            plan.note(format!(
                "{}: identical sha256, nothing to do",
                binary_dest.display()
            ));
            plan.note("binary: unchanged".to_string());
        }
        BinaryDecision::Install => {
            plan.create_dir(options.prefix.join("bin"));
            plan.write(built.clone(), binary_dest.clone(), "install 0755");
        }
        BinaryDecision::InstallForced => {
            plan.note(format!(
                "--force: overwriting {} (sha256 differs)",
                binary_dest.display()
            ));
            plan.create_dir(options.prefix.join("bin"));
            plan.write(built.clone(), binary_dest.clone(), "install 0755 (forced)");
        }
        BinaryDecision::Refuse(why) => bail!("{why}"),
    }

    // 4. Distribution packages: reported only, never touched.
    let foreign = detect_distribution_packages();
    if foreign.is_empty() {
        plan.note("package managers: no `preload-ng` package found".to_string());
    }
    for package in &foreign {
        plan.note(format!(
            "package manager `{}` already owns {PRODUCT}: {}. \
             This install does not touch it. Two copies of the same daemon on one \
             machine fight over the state database. Remove the packaged one \
             (`sudo {} remove {PRODUCT}`), or install into a private --prefix.",
            package.manager, package.line, package.manager
        ));
    }

    // 5. Unit file: audited, then placed.
    let (unit, problems) =
        packaging::load_packaged_unit(options.user).map_err(anyhow::Error::msg)?;
    if !problems.is_empty() {
        bail!(
            "the packaged unit fails its own audit ({}):\n{}",
            packaging::packaged_unit_path(options.user).display(),
            problems.join("\n")
        );
    }
    let unit_dir = resolve_unit_dir(options);
    let unit_name = if options.user {
        "preload-ng@user.service"
    } else {
        "preload-ng.service"
    };
    let unit_dest = unit_dir.join(unit_name);
    plan.note(format!(
        "unit: {} -> {} (audited, {} directives)",
        packaging::packaged_unit_path(options.user).display(),
        unit_dest.display(),
        unit.entries.len()
    ));
    if unit_dir == Path::new(SYSTEM_UNIT_DIR) && Path::new(VENDOR_UNIT_DIR).is_dir() {
        plan.note(format!(
            "{VENDOR_UNIT_DIR} exists (distribution units); nothing is written there, \
             the unit goes to {SYSTEM_UNIT_DIR}"
        ));
    }
    plan.create_dir(unit_dir.clone());
    plan.write(
        packaging::packaged_unit_path(options.user),
        unit_dest.clone(),
        "unit file (new, 0644)",
    );

    // 7. State path warning, before any start advice.
    let system_config = PathBuf::from(CONFIG_DIR).join("config.toml");
    let user_config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|dir| dir.join(PRODUCT).join("config.toml"));
    let mut config_probe = vec![system_config.clone()];
    if let Some(path) = &user_config {
        config_probe.push(path.clone());
    }
    let state_set = config_sets_state_path(&config_probe);
    let user_db = user_default_state_db();
    plan.note(format!(
        "state_path in config: {}",
        match state_set {
            Some(true) => "set".to_string(),
            Some(false) => "not set".to_string(),
            None => "no config file found".to_string(),
        }
    ));
    if !options.user
        && let Some(db) = &user_db
        && db.is_file()
        && state_set != Some(true)
    {
        plan.note(format!(
            "WARNING: {} exists but the config does not set state_path. A system \
             service runs with User=root and systemd sets no HOME, so it cannot read \
             that file: your learning is invisible to it and the service starts from \
             an empty model. Set persistence.state_path to that file, or use \
             StateDirectory= (this unit sets StateDirectory=preload-ng, i.e. \
             {STATE_DIR}) and point state_path there. Ask before starting the service.",
            db.display()
        ));
    }

    // 8. Configuration file: never rewritten unless --force.
    let config_dest_dir = if options.user {
        user_config
            .clone()
            .map(|p| p.parent().unwrap_or(Path::new(".")).to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/etc/preload-ng"))
    } else {
        PathBuf::from(CONFIG_DIR)
    };
    let config_dest = config_dest_dir.join("config.toml");
    plan.create_dir(config_dest_dir.clone());
    let example = options.repo_root.join(EXAMPLE_CONFIG);
    if config_dest.exists() {
        plan.note(format!(
            "config: {} exists, left untouched",
            config_dest.display()
        ));
    } else {
        plan.write(
            example.clone(),
            config_dest.clone(),
            "new config from example (0644)",
        );
    }
    if options.force && config_dest.exists() {
        plan.note(format!(
            "--force: {} would be replaced by {EXAMPLE_CONFIG}",
            config_dest.display()
        ));
    }

    // 6. No enable, no start, ever.
    plan.note(format!("unit name: {unit_name}"));
    plan.note(format!(
        "writes: {}",
        plan.writes
            .iter()
            .map(|(_, to, _)| to.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    Ok(plan)
}

fn print_plan(plan: &Plan) {
    for line in &plan.lines {
        println!("  {line}");
    }
}

/// Run `cargo xtask install`.
pub fn run(options: &InstallOptions) -> Result<()> {
    let plan = plan(options)?;
    println!(
        "cargo xtask install{}",
        if options.dry_run { " (dry run)" } else { "" }
    );
    print_plan(&plan);

    if options.dry_run {
        println!(
            "
--dry-run: nothing was written."
        );
        print_next_steps(options);
        return Ok(());
    }

    // Writing needs the rights to write them. Say so plainly instead of
    // letting each copy fail with its own errno.
    if !nix::unistd::geteuid().is_root() {
        bail!(
            "not root: writing the binary, the unit file and {} needs root. \
             Re-run with `sudo`, or use --dry-run to see the plan, \
             or --prefix $HOME/.local with --user.",
            if options.user {
                "the user config".to_string()
            } else {
                CONFIG_DIR.to_string()
            }
        );
    }

    for dir in &plan.creates_dir {
        std::fs::create_dir_all(dir.as_path())
            .with_context(|| format!("cannot create {}", dir.display()))?;
    }

    for (from, to, note) in &plan.writes {
        if from == to {
            continue;
        }
        println!("  copy {} -> {} ({note})", from.display(), to.display());
        if to.exists() {
            println!("  overwrite {} ({note}): ok", to.display());
        }
        std::fs::copy(from, to).with_context(|| format!("cannot write {}", to.display()))?;
        if to.file_name().is_some_and(|n| n == PRODUCT) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("cannot chmod {}", to.display()))?;
        }
    }

    println!(
        "
nothing was enabled and nothing was started."
    );
    print_next_steps(options);
    Ok(())
}

fn print_next_steps(options: &InstallOptions) {
    let unit_name = if options.user {
        "preload-ng@user.service"
    } else {
        "preload-ng.service"
    };
    let scope = if options.user {
        "systemctl --user"
    } else {
        "sudo systemctl"
    };
    let dir = resolve_unit_dir(options);
    println!();
    println!("Next steps, in this order (not run by this command):");
    println!("  1. {scope} daemon-reload");
    println!("  2. systemd-analyze verify {}/{unit_name}", dir.display());
    println!("  3. {scope} enable {unit_name}   (persist across boot)");
    println!("  4. {scope} start {unit_name}    (start now)");
    println!("  5. {scope} status {unit_name}   then `preload-ng top`");
    println!("  Check the state_path warning above before 4.");
}
