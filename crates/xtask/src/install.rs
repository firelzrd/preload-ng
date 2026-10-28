#![allow(clippy::print_stdout)]

//! `cargo xtask install`.
//!
//! The checks run in the order a user needs the answers: can a unit be
//! installed here at all, is there something to install, is it safe to
//! overwrite what is already there, is a distribution package in the way, and
//! only then which paths are written. Everything is printed before it is
//! written, and `--dry-run` writes nothing at all.
//!
//! Deliberately NOT done: `systemctl enable`, `systemctl start`, and any
//! `dpkg`/`pacman` operation. Installing a file is not the same as deciding to
//! run a root daemon with fanotify on your filesystems; that is the operator's
//! call, so the command ends by printing the commands to run.

use crate::packaging;
use crate::packaging::UnitFile;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Product name, as it appears in `--version` and in the installed file name.
pub const PRODUCT: &str = "preload-ng";
/// Default install prefix; `--prefix` overrides it.
pub const DEFAULT_PREFIX: &str = "/usr/local";
/// System unit directory: an administrator's directory, not the packaging one.
pub const SYSTEM_UNIT_DIR: &str = "/etc/systemd/system";
/// Distribution unit directory: detected and mentioned, never written to.
pub const VENDOR_UNIT_DIR: &str = "/usr/lib/systemd/system";
/// Learned state (unrecoverable data).
pub const STATE_DIR: &str = "/var/lib/preload-ng";
/// System configuration.
pub const CONFIG_DIR: &str = "/etc/preload-ng";
/// Relative path of the example config inside the repository.
pub const EXAMPLE_CONFIG: &str = "docs/config.example.toml";
/// Unit file names.
pub const SYSTEM_UNIT_NAME: &str = "preload-ng.service";
/// Unit file name of the user service.
pub const USER_UNIT_NAME: &str = "preload-ng@user.service";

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
    /// Files whose content is generated here (the unit, whose `ExecStart` must
    /// name the binary at the chosen prefix).
    pub text_writes: Vec<(PathBuf, String, String)>,
    pub creates_dir: Vec<PathBuf>,
    /// Set when the guard refuses: the plan is printed, then the command fails.
    pub blocked: Option<String>,
}

impl Plan {
    fn note(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    fn write(&mut self, from: PathBuf, to: PathBuf, note: impl Into<String>) {
        self.writes.push((from, to, note.into()));
    }

    fn write_text(&mut self, to: PathBuf, content: String, note: impl Into<String>) {
        self.text_writes.push((to, content, note.into()));
    }

    fn create_dir(&mut self, dir: PathBuf) {
        if !self.creates_dir.contains(&dir) {
            self.creates_dir.push(dir);
        }
    }
}

/// A version parsed out of a `--version` line: the numeric triple and, after a `-`, the
/// pre-release identifiers. Build metadata after a `+` is dropped, as semver says it does not
/// affect precedence.
///
/// Ordered by semver precedence: the triple numerically (`0.3.10` > `0.3.9`), and for the
/// same triple a pre-release below the release (`0.4.0-beta2` < `0.4.0`), pre-releases
/// compared identifier by identifier (numeric ones numerically and below alphanumeric ones,
/// alphanumeric ones in ASCII order, a shorter list below a longer one it begins).
///
/// The pre-release once was dropped, so `0.4.0-beta1` and `0.4.0-beta2` were "the same
/// version, a different build", and installing beta2 over beta1 needed `--force`, which also
/// overwrites the config.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Prerelease,
}

/// Pre-release identifiers; none for a release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prerelease(pub Vec<Identifier>);

/// One dot-separated pre-release identifier. The variant order is the precedence: numeric
/// identifiers rank below alphanumeric ones.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Identifier {
    Numeric(u64),
    Alphanumeric(String),
}

impl Ord for Prerelease {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.0.is_empty(), other.0.is_empty()) {
            (true, true) => Ordering::Equal,
            // A release ranks above any of its pre-releases.
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.0.cmp(&other.0),
        }
    }
}

impl PartialOrd for Prerelease {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Version {
    /// A release (no pre-release).
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: Prerelease::default(),
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (i, identifier) in self.pre.0.iter().enumerate() {
            f.write_str(if i == 0 { "-" } else { "." })?;
            match identifier {
                Identifier::Numeric(n) => write!(f, "{n}")?,
                Identifier::Alphanumeric(s) => f.write_str(s)?,
            }
        }
        Ok(())
    }
}

/// Parse a version out of a `--version` line.
///
/// Accepts `preload-ng 0.3.5`, `0.3.5`, `cli 0.3.4`, a pre-release like `0.4.0-beta2` or
/// `0.3.5-dirty`, and build metadata like `0.3.5+abc`. Anything that is not three
/// dot-separated numbers is `None`, and callers must treat `None` as "unknown", never as
/// "old".
pub fn parse_version(text: &str) -> Option<Version> {
    let token = text
        .split_whitespace()
        .rev()
        .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let token = token.split('+').next().unwrap_or(token);
    let (core, pre) = match token.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (token, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre {
        None => Prerelease::default(),
        Some(pre) => Prerelease(
            pre.split('.')
                .map(|identifier| {
                    if identifier.is_empty() {
                        None
                    } else if identifier.bytes().all(|b| b.is_ascii_digit()) {
                        identifier.parse().ok().map(Identifier::Numeric)
                    } else {
                        Some(Identifier::Alphanumeric(identifier.to_string()))
                    }
                })
                .collect::<Option<Vec<_>>>()?,
        ),
    };
    Some(Version {
        major,
        minor,
        patch,
        pre,
    })
}

/// Compare two versions by semver precedence (see [`Version`]).
pub fn compare_versions(a: &Version, b: &Version) -> Ordering {
    a.cmp(b)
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
    /// Refused without `--force`. The string says what to fix.
    Refuse(String),
}

/// Decide what to do with the binary. Pure function; the cases are pinned in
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

    let Some(existing_version) = existing.version.clone() else {
        return refusal(format!(
            "cannot read a version from {} (`--version` printed no version); refusing to \
             overwrite a binary we cannot identify. Check it with `{PRODUCT} --version` \
             and re-run with `--force` if you are sure.",
            existing.path.display()
        ));
    };

    match compare_versions(&existing_version, &new_version) {
        Ordering::Greater => refusal(format!(
            "{} is version {existing_version} and the build to install is {new_version}: \
             that is a downgrade, and the older binary cannot read the newer state \
             database. Install the matching source, or re-run with `--force`.",
            existing.path.display()
        )),
        Ordering::Equal => refusal(format!(
            "{} has the same version {existing_version} but a different sha256 \
             ({} != {new_sha256}): a different build of the same version, and neither is \
             newer than the other. Re-run with `--force` to overwrite it.",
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

/// `--version` of a binary: the parsed version and the raw line.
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
        let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        else {
            return false;
        };
        dir.join("systemd").is_dir()
    } else {
        Path::new("/run/systemd/system").is_dir()
    }
}

/// Where the unit file goes.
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
        PathBuf::from(SYSTEM_UNIT_DIR)
    }
}

/// Unit file name for a flavour.
pub fn unit_name(user: bool) -> &'static str {
    if user {
        USER_UNIT_NAME
    } else {
        SYSTEM_UNIT_NAME
    }
}

/// A distribution package that already owns the name.
#[derive(Debug, Clone)]
pub struct ForeignPackage {
    pub manager: &'static str,
    pub line: String,
}

/// Package names that own a readahead daemon in a distribution: the product name
/// and the upstream name. The upstream `preload` package ships `/usr/sbin/preload`
/// and its own unit; two readahead daemons on one machine observe the same opens
/// and prefetch the same files.
pub const PACKAGING_NAMES: &[&str] = &[PRODUCT, "preload"];

/// Ask the package managers. Reading only; nothing is installed or removed.
pub fn detect_distribution_packages() -> Vec<ForeignPackage> {
    let mut found = Vec::new();
    for name in PACKAGING_NAMES {
        for (manager, args) in [
            ("dpkg-query", vec!["-W", name]),
            ("pacman", vec!["-Qi", name]),
        ] {
            let Ok(output) = std::process::Command::new(manager).args(&args).output() else {
                continue;
            };
            if output.status.success() {
                found.push(ForeignPackage {
                    manager,
                    line: format!("{name}: {}", String::from_utf8_lossy(&output.stdout).trim()),
                });
            }
        }
    }
    found
}
/// Does the config the service will read set `state_path`?
/// `None` means no config file was found.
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

/// The state database the daemon's own XDG resolution would pick.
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
        bail!(
            "no systemd {} instance detected (/run/systemd/system, \
             $XDG_RUNTIME_DIR/systemd with --user). A unit cannot be installed here. \
             docs/packaging.md has the manual (no-systemd) procedure: install the binary \
             and run the daemon by hand.",
            if options.user { "user" } else { "system" }
        );
    }
    plan.note(format!(
        "systemd: detected ({})",
        if options.user {
            "user instance"
        } else {
            SYSTEM_UNIT_DIR
        }
    ));

    // 2. There must be a built binary. Building it is not done here: a daemon
    //    that marks every filesystem and reads every /proc is built on purpose.
    let built = options.repo_root.join("target/release/cli");
    if !built.is_file() {
        bail!(
            "no prebuilt binary at {}. Build it first: `cargo build --release -p cli`. \
             The crate is `cli`; the installed file is {PRODUCT}.",
            built.display()
        );
    }
    plan.note(format!("binary: {} (built)", built.display()));

    let (parsed, version_line) = read_version(&built)?;
    let new_version = parsed.unwrap_or(Version::new(0, 0, 0));
    plan.note(format!("built version: {version_line}"));

    // 3. Existing installation, and the downgrade guard.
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
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        ));
    }

    match decide_binary(existing.as_ref(), &new_sha, new_version, options.force) {
        BinaryDecision::UpToDate => {
            plan.note(format!(
                "binary: {} is byte-identical to the build, nothing to do",
                binary_dest.display()
            ));
        }
        BinaryDecision::Install => {
            plan.create_dir(options.prefix.join("bin"));
            plan.write(built.clone(), binary_dest.clone(), "install, 0755");
        }
        BinaryDecision::InstallForced => {
            plan.note(format!(
                "--force: overwriting {} (sha256 differs)",
                binary_dest.display()
            ));
            plan.create_dir(options.prefix.join("bin"));
            plan.write(built.clone(), binary_dest.clone(), "install, 0755 (forced)");
        }
        BinaryDecision::Refuse(why) => plan.blocked = Some(why),
    }

    // 4. Distribution packages: reported, never touched.
    let foreign = detect_distribution_packages();
    if foreign.is_empty() {
        plan.note("package managers: no preload-ng / preload package found (dpkg-query, pacman)");
    }
    for package in &foreign {
        plan.note(format!(
            "package manager `{}` already owns a readahead daemon: {}. Nothing here touches \
             it. Two daemons on one machine observe the same opens and prefetch the same \
             files, and the packaged unit competes with this one for the service name. \
             Remove the packaged one (`sudo apt remove <that package>`), or install with a \
             private --prefix and --unit-dir.",
            package.manager, package.line
        ));
    }

    // 5. Unit file: audited, then placed. A unit that fails its own audit is
    //    refused, not installed.
    let (unit, problems) =
        packaging::load_packaged_unit(options.user).map_err(anyhow::Error::msg)?;
    if !problems.is_empty() {
        bail!(
            "the packaged unit fails its own audit ({}):\n{}",
            packaging::packaged_unit_path(options.user).display(),
            problems.join("\n")
        );
    }
    let unit_dir = resolve_unit_dir(options.user, options.unit_dir.as_deref());
    let unit_dest = unit_dir.join(unit_name(options.user));
    plan.note(format!(
        "unit: audited {} ({} directives) -> {}",
        packaging::packaged_unit_path(options.user).display(),
        unit.entries.len(),
        unit_dest.display()
    ));
    if unit_dir == Path::new(SYSTEM_UNIT_DIR) && Path::new(VENDOR_UNIT_DIR).is_dir() {
        plan.note(format!(
            "{VENDOR_UNIT_DIR} exists (distribution units); nothing is written there, the \
             unit goes to {SYSTEM_UNIT_DIR}"
        ));
    }
    plan.create_dir(unit_dir.clone());
    let unit_text =
        packaging::unit_text_for_install(options.user, &binary_dest).map_err(anyhow::Error::msg)?;
    plan.write_text(unit_dest.clone(), unit_text, "unit file, 0644");

    // 6. No enable, no start, ever.
    plan.note(format!("unit name: {}", unit_name(options.user)));
    plan.note("enable/start: NOT run by this command (printed at the end)".to_string());

    // 7. State path warning, printed before any advice about starting.
    let system_config = PathBuf::from(CONFIG_DIR).join("config.toml");
    let user_config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|dir| dir.join(PRODUCT).join("config.toml"));
    let mut probe = vec![system_config];
    if let Some(path) = &user_config {
        probe.push(path.clone());
    }
    let state_set = config_sets_state_path(&probe);
    plan.note(format!(
        "state_path in config: {}",
        match state_set {
            Some(true) => "set",
            Some(false) => "not set",
            None => "no config file found",
        }
    ));
    if !options.user
        && let Some(db) = user_default_state_db()
        && db.is_file()
        && state_set != Some(true)
    {
        plan.note(format!(
            "WARNING: {} exists and the config does not set state_path. The system service \
             runs as User=root and systemd sets no HOME for services, so it cannot read \
             that file: your learning is invisible to it and the service starts from an \
             empty model. Set persistence.state_path to it, or point state_path at the \
             StateDirectory= of this unit ({STATE_DIR}). Decide before starting.",
            db.display()
        ));
    }

    // 8. Configuration file: an existing one is never touched; overwriting it
    //    is what --force means here.
    let config_dest_dir = if options.user {
        user_config
            .as_ref()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from(CONFIG_DIR))
    } else {
        PathBuf::from(CONFIG_DIR)
    };
    let config_dest = config_dest_dir.join("config.toml");
    plan.create_dir(config_dest_dir);
    let example = options.repo_root.join(EXAMPLE_CONFIG);
    if config_dest.exists() {
        if options.force {
            plan.note(format!(
                "config: {} exists and --force was given: replaced by {EXAMPLE_CONFIG}",
                config_dest.display()
            ));
            plan.write(example, config_dest, "config, 0644 (forced)");
        } else {
            plan.note(format!(
                "config: {} exists, left untouched (overwriting needs --force)",
                config_dest.display()
            ));
        }
    } else {
        plan.note(format!(
            "config: {} does not exist; created from {EXAMPLE_CONFIG}",
            config_dest.display()
        ));
        plan.write(example, config_dest, "new config, 0644");
    }

    let mut targets: Vec<String> = plan
        .writes
        .iter()
        .map(|(_, to, _)| to.display().to_string())
        .collect();
    targets.extend(
        plan.text_writes
            .iter()
            .map(|(to, _, _)| to.display().to_string()),
    );
    plan.note(format!("writes: {}", targets.join(", ")));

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

    if let Some(why) = &plan.blocked {
        println!("\nrefused: {why}");
        bail!("{why}");
    }

    if options.dry_run {
        println!("\n--dry-run: nothing was written.");
        print_next_steps(options);
        return Ok(());
    }

    // Writing needs the right to write. Say so plainly, instead of letting
    // every copy fail with its own errno.
    if !nix::unistd::geteuid().is_root() {
        bail!(
            "not root (euid {}): writing {}, the unit file and {CONFIG_DIR} needs root. \
             Re-run with sudo, use --dry-run to see the plan, or install a user service \
             with --user --prefix $HOME/.local.",
            nix::unistd::geteuid(),
            binary_dest(options).display()
        );
    }

    for dir in &plan.creates_dir {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }

    for (from, to, note) in &plan.writes {
        println!("  copy {} -> {} ({note})", from.display(), to.display());
        std::fs::copy(from, to).with_context(|| format!("cannot write {}", to.display()))?;
        if to.file_name().is_some_and(|name| name == PRODUCT) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("cannot chmod {}", to.display()))?;
        }
    }

    for (to, content, note) in &plan.text_writes {
        println!("  write {} ({note})", to.display());
        std::fs::write(to, content).with_context(|| format!("cannot write {}", to.display()))?;
    }

    println!("\nnothing was enabled and nothing was started.");
    print_next_steps(options);
    Ok(())
}

/// Where the binary goes, for messages.
pub fn binary_dest(options: &InstallOptions) -> PathBuf {
    options.prefix.join("bin").join(PRODUCT)
}

fn print_next_steps(options: &InstallOptions) {
    let name = unit_name(options.user);
    let scope = if options.user {
        "systemctl --user"
    } else {
        "sudo systemctl"
    };
    let dir = resolve_unit_dir(options.user, options.unit_dir.as_deref());
    println!();
    println!("Next steps, in this order (not run by this command):");
    println!("  1. {scope} daemon-reload");
    println!("  2. systemd-analyze verify {}/{name}", dir.display());
    println!("  3. {scope} enable {name}   (persist across boot)");
    println!("  4. {scope} start {name}    (start now)");
    println!("  5. {scope} status {name}   and then `preload-ng top`");
    println!("Read the state_path line above before 4.");
}

/// Re-exported for the tests: the audit entry point used by `install`.
pub fn audit(unit: &UnitFile, user_service: bool) -> Vec<String> {
    packaging::audit_for_flavour(unit, user_service)
}
