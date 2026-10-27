#![allow(clippy::print_stdout)]

//! Parsing and auditing of the packaged systemd units.
//!
//! This is the part of the packaging that must not rot. The unit files in
//! `packaging/` are the product; a later developer adding one of the standard
//! "hardening" lines breaks the daemon in a way that shows up weeks later as
//! "fanotify unavailable". So the rules are code, asserted by
//! `crates/xtask/tests/unit_audit.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Directives that must never appear in a preload-ng unit. Each entry states
/// the damage, which is what a later developer needs to read before adding it.
pub const FORBIDDEN_DIRECTIVES: &[(&str, &str)] = &[
    (
        "ProtectProc",
        "ProtectProc=invisible hides other users' /proc/<pid>/maps and /proc/<pid>/exe, which is the source the scored maps are built from (observation/procfs_source.rs).",
    ),
    (
        "ProcSubset",
        "ProcSubset= only means something together with ProtectProc=, which is forbidden above.",
    ),
    (
        "DynamicUser",
        "DynamicUser=yes hands StateDirectory= to a transient uid that stops existing when the unit stops, so the learned database is owned by a uid that is not in /etc/passwd.",
    ),
    (
        "IOSchedulingClass",
        "The measured host's elevator is ADIOS 3.3.0, which never consults ioprio; the line only creates the belief that I/O priority is honoured.",
    ),
    (
        "IOScheduling",
        "Same as IOSchedulingClass=: ioprio is ignored by the ADIOS elevator, and the daemon asks for ionice IDLE itself (crates/cli/src/priority.rs).",
    ),
    (
        "CPUScheduling",
        "A CPU scheduling policy is not what protects the desktop here. Nice= is (measured: every thread inherits the unit's Nice=19, because systemd sets it before exec).",
    ),
];

/// Syscalls the SystemCallFilter allow-list must name.
///
/// `systemd-analyze syscall-filter` on the measured host: `fanotify_init` and
/// `fanotify_mark` belong to `@privileged`, which `@system-service` does not
/// include; `mincore` exists only in `@known`.
pub const REQUIRED_SYSCALLS: &[&str] = &["mincore", "fanotify_init", "fanotify_mark"];

/// A unit file read into sections and key/value pairs.
#[derive(Debug, Clone, Default)]
pub struct UnitFile {
    pub sections: Vec<String>,
    /// `(section, key, value)` in file order; comments are dropped.
    pub entries: Vec<(String, String, String)>,
}

impl UnitFile {
    /// Parse a unit file. This is a directive audit parser, not a reimplementation
    /// of systemd's parser: comments, sections and `Key=value` lines.
    pub fn parse(text: &str) -> Self {
        let mut parsed = Self::default();
        let mut section = String::new();
        for raw in text.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                section = trimmed[1..trimmed.len() - 1].to_string();
                if !parsed.sections.contains(&section) {
                    parsed.sections.push(section.clone());
                }
                continue;
            }
            let Some((key, value)) = trimmed.split_once('=') else {
                continue;
            };
            parsed.entries.push((
                section.clone(),
                key.trim().to_string(),
                value.trim().to_string(),
            ));
        }
        parsed
    }

    /// All values of a key in a section, in file order.
    pub fn values(&self, section: &str, key: &str) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(s, k, _)| s == section && k == key)
            .map(|(_, _, v)| v.clone())
            .collect()
    }

    /// First value of a key in a section.
    pub fn value(&self, section: &str, key: &str) -> Option<String> {
        self.values(section, key).into_iter().next()
    }

    /// Directives grouped as `section:key` for reporting.
    pub fn directives(&self) -> BTreeMap<String, Vec<String>> {
        let mut map = BTreeMap::new();
        for (section, key, value) in &self.entries {
            map.entry(format!("{section}:{key}"))
                .or_insert_with(Vec::new)
                .push(value.clone());
        }
        map
    }
}

/// Audit the rules that apply to both unit flavours. Empty means acceptable.
pub fn audit_unit(unit: &UnitFile) -> Vec<String> {
    let mut problems = Vec::new();

    for (forbidden, reason) in FORBIDDEN_DIRECTIVES {
        let hits: Vec<String> = unit
            .entries
            .iter()
            .filter(|(_, key, _)| key.starts_with(forbidden))
            .map(|(section, key, value)| format!("[{section}] {key}={value}"))
            .collect();
        for hit in hits {
            problems.push(format!("{hit}: forbidden ({reason})"));
        }
    }

    // A deny-list (`~`) removes syscalls the daemon needs.
    for value in unit.values("Service", "SystemCallFilter") {
        if value.split_whitespace().any(|token| token.starts_with('~')) {
            problems.push(format!(
                "[Service] SystemCallFilter={value}: deny-list (~) is forbidden; fanotify_init and fanotify_mark live in @privileged, nice/ioprio_set/setpriority live in @resources"
            ));
        }
    }

    // The allow-list must name what @system-service does not carry.
    let allowed: Vec<String> = unit
        .values("Service", "SystemCallFilter")
        .iter()
        .filter(|value| !value.split_whitespace().any(|token| token.starts_with('@')))
        .flat_map(|value| value.split_whitespace().map(str::to_string))
        .collect();
    for required in REQUIRED_SYSCALLS {
        if !allowed.iter().any(|token| token == required) {
            problems.push(format!(
                "[Service] SystemCallFilter: allow-list is missing `{required}` (@system-service does not contain it)"
            ));
        }
    }

    // Requirements that come from measured behaviour.
    for (section, key, expected) in [
        ("Service", "Nice", "19"),
        ("Service", "Restart", "on-failure"),
    ] {
        match unit.value(section, key).as_deref() {
            Some(value) if value == expected => {}
            Some(value) => problems.push(format!(
                "[{section}] {key}={value}: expected {expected} (measured on the host, see docs/packaging.md)"
            )),
            None => problems.push(format!("[{section}] {key} is missing (expected {expected})")),
        }
    }

    for (section, key) in [
        ("Service", "RestartSec"),
        ("Unit", "StartLimitIntervalSec"),
        ("Unit", "StartLimitBurst"),
    ] {
        if unit.value(section, key).is_none() {
            problems.push(format!("[{section}] {key} is missing"));
        }
    }

    for key in ["ExecStart", "KillSignal", "ExecReload", "RuntimeDirectory"] {
        if unit.value("Service", key).is_none() {
            problems.push(format!("[Service] {key} is missing"));
        }
    }

    if unit.value("Install", "WantedBy").is_none() {
        problems.push("[Install] WantedBy is missing".to_string());
    }

    problems
}

/// Audit the system unit: it runs as root, owns the learned database and
/// carries the fanotify capabilities.
pub fn audit_system_unit(unit: &UnitFile) -> Vec<String> {
    let mut problems = audit_unit(unit);

    for (key, expected) in [
        ("User", "root"),
        ("Group", "preload-ng"),
        ("StateDirectory", "preload-ng"),
    ] {
        match unit.value("Service", key).as_deref() {
            Some(value) if value == expected => {}
            Some(value) => problems.push(format!("[Service] {key}={value}: expected {expected}")),
            None => problems.push(format!("[Service] {key} is missing (expected {expected})")),
        }
    }

    let caps: Vec<String> = unit
        .value("Service", "CapabilityBoundingSet")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if unit.value("Service", "CapabilityBoundingSet").is_none() {
        problems.push("[Service] CapabilityBoundingSet is missing".to_string());
    }
    if !caps.iter().any(|c| c == "CAP_SYS_ADMIN") {
        problems.push(
            "[Service] CapabilityBoundingSet: CAP_SYS_ADMIN is required by fanotify_init(FAN_UNLIMITED_QUEUE) and fanotify_mark(FAN_MARK_FILESYSTEM)"
                .to_string(),
        );
    }
    for cap in ["CAP_SETUID", "CAP_SETGID"] {
        if !caps.iter().any(|c| c == cap) {
            problems.push(format!(
                "[Service] CapabilityBoundingSet: {cap} is required for a plugin's `user =` to drop privileges before exec; without it such a plugin never starts"
            ));
        }
    }
    if caps.iter().any(|c| c == "CAP_FANOTIFY_ACCESS_PERMISSIONS") {
        problems.push(
            "[Service] CapabilityBoundingSet: CAP_FANOTIFY_ACCESS_PERMISSIONS is not needed (no FAN_CLASS_PERM, FAN_REPORT_FID or FAN_RENAME in observation/fanotify/)"
                .to_string(),
        );
    }

    problems
}

/// Audit the user unit: it has no capabilities and must not pretend otherwise.
pub fn audit_user_unit(unit: &UnitFile) -> Vec<String> {
    let mut problems = audit_unit(unit);

    for key in ["User", "Group", "AmbientCapabilities", "StateDirectory"] {
        if let Some(value) = unit.value("Service", key) {
            problems.push(format!(
                "[Service] {key}={value}: a user unit runs as the signed-in user; root identity and root directory setup belong to the system unit"
            ));
        }
    }

    if unit.value("Install", "WantedBy").as_deref() != Some("default.target") {
        problems
            .push("[Install] WantedBy=default.target is what a user manager starts".to_string());
    }

    if unit
        .value("Service", "Environment")
        .is_none_or(|v| !v.contains("XDG_CACHE_HOME"))
    {
        problems.push(
            "[Service] Environment=XDG_CACHE_HOME= is missing: the state database path comes from XDG_CACHE_HOME and HOME, and systemd sets neither for a service"
                .to_string(),
        );
    }

    problems
}

/// Audit by flavour.
pub fn audit_for_flavour(unit: &UnitFile, user_service: bool) -> Vec<String> {
    if user_service {
        audit_user_unit(unit)
    } else {
        audit_system_unit(unit)
    }
}

/// Where the packaged units live in the repository.
pub fn packaged_unit_path(user_service: bool) -> PathBuf {
    let name = if user_service {
        "preload-ng@user.service"
    } else {
        "preload-ng.service"
    };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("packaging")
        .join(name)
}

/// Read and audit one packaged unit.
pub fn load_packaged_unit(user_service: bool) -> Result<(UnitFile, Vec<String>), String> {
    let path = packaged_unit_path(user_service);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let unit = UnitFile::parse(&text);
    let problems = audit_for_flavour(&unit, user_service);
    Ok((unit, problems))
}

/// Read a packaged unit and point its `ExecStart` at the installed binary.
///
/// The unit in the repository names `/usr/local/bin/preload-ng`. An install with
/// `--prefix /opt/preload-ng` puts the binary at `/opt/preload-ng/bin/preload-ng`,
/// and a unit whose `ExecStart` points at a path that does not exist fails at
/// start. The first token of `ExecStart` is rewritten; the arguments are kept.
pub fn unit_text_for_install(user_service: bool, install_path: &Path) -> Result<String, String> {
    let path = packaged_unit_path(user_service);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let install = install_path.display().to_string();
    let rewritten: Vec<String> = text
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if !trimmed.starts_with("ExecStart=") {
                return line.to_string();
            }
            let rest = trimmed.trim_start_matches("ExecStart=").trim();
            let mut tokens = rest.split_whitespace();
            let Some(first) = tokens.next() else {
                return line.to_string();
            };
            if first == install {
                return line.to_string();
            }
            let args: Vec<&str> = tokens.collect();
            if args.is_empty() {
                format!("ExecStart={install}")
            } else {
                format!("ExecStart={install} {}", args.join(" "))
            }
        })
        .collect();
    let out = rewritten.join("\n");

    // A unit whose ExecStart does not name the installed binary is a bug here,
    // not something to ship.
    let unit = UnitFile::parse(&out);
    let exec = unit
        .value("Service", "ExecStart")
        .ok_or_else(|| format!("{} has no ExecStart", path.display()))?;
    if !exec.starts_with(&install) {
        return Err(format!(
            "the packaged unit's ExecStart ({exec}) does not start at the install path {install}; fix packaging/{} before installing",
            if user_service {
                "preload-ng@user.service"
            } else {
                "preload-ng.service"
            }
        ));
    }
    Ok(out)
}
