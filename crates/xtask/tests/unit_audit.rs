//! Directive audit of the packaged systemd units.
//!
//! These tests exist to make a specific future regression impossible: someone
//! adds a "hardening" line to `packaging/preload-ng.service`, the daemon
//! starts, and weeks later it turns out fanotify never worked, or every scored
//! map of a running executable is zero, or the learned database is owned by a
//! uid that no longer exists. Each of those is measured on this host, and each
//! is asserted here.

use xtask::packaging::{
    FORBIDDEN_DIRECTIVES, REQUIRED_SYSCALLS, UnitFile, audit_for_flavour, packaged_unit_path,
};

fn load(user_service: bool) -> UnitFile {
    let path = packaged_unit_path(user_service);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    UnitFile::parse(&text)
}

#[test]
fn system_unit_passes_the_audit() {
    let unit = load(false);
    let problems = audit_for_flavour(&unit, false);
    assert!(
        problems.is_empty(),
        "packaging/preload-ng.service must pass the audit, got:\n{}",
        problems.join("\n")
    );
}

#[test]
fn user_unit_passes_the_audit() {
    let unit = load(true);
    let problems = audit_for_flavour(&unit, true);
    assert!(
        problems.is_empty(),
        "packaging/preload-ng@user.service must pass the audit, got:\n{}",
        problems.join("\n")
    );
}

/// The whole point: none of the measured killers may appear.
#[test]
fn packaged_units_have_none_of_the_forbidden_directives() {
    for user_service in [false, true] {
        let unit = load(user_service);
        for (forbidden, reason) in FORBIDDEN_DIRECTIVES {
            let hits: Vec<(String, String)> = unit
                .entries
                .iter()
                .filter(|(_, key, _)| key.starts_with(forbidden))
                .map(|(section, key, value)| (format!("{section}:{key}"), value.clone()))
                .collect();
            assert!(
                hits.is_empty(),
                "{} (user={user_service}) contains {forbidden} ({hits:?}): {reason}",
                packaged_unit_path(user_service).display()
            );
        }
    }
}

/// `SystemCallFilter=~@privileged @resources` deletes fanotify_init,
/// fanotify_mark, nice, ioprio_set and setpriority. Only allow-lists are
/// allowed.
#[test]
fn system_call_filter_is_never_a_deny_list() {
    for user_service in [false, true] {
        let unit = load(user_service);
        for value in unit.values("Service", "SystemCallFilter") {
            assert!(
                !value.split_whitespace().any(|t| t.starts_with('~')),
                "SystemCallFilter={value} is a deny-list (user={user_service})"
            );
        }
    }
}

/// @system-service does not contain fanotify_init/fanotify_mark (@privileged)
/// and does not contain mincore (@known). They must be named explicitly.
#[test]
fn allow_list_names_the_syscalls_system_service_lacks() {
    for user_service in [false, true] {
        let unit = load(user_service);
        let allowed: Vec<String> = unit
            .values("Service", "SystemCallFilter")
            .iter()
            .flat_map(|v| v.split_whitespace().map(str::to_string))
            .collect();
        for required in REQUIRED_SYSCALLS {
            assert!(
                allowed.iter().any(|t| t == required),
                "{required} missing from the SystemCallFilter allow-list (user={user_service}): {allowed:?}"
            );
        }
    }
}

/// Nice=19 unifies all threads (the daemon's own nice() reaches main only),
/// and Restart=on-failure is what keeps a tick failure from ending the run.
#[test]
fn measured_behaviour_directives_are_present() {
    for user_service in [false, true] {
        let unit = load(user_service);
        assert_eq!(
            unit.value("Service", "Nice").as_deref(),
            Some("19"),
            "user={user_service}"
        );
        assert_eq!(
            unit.value("Service", "Restart").as_deref(),
            Some("on-failure"),
            "user={user_service}"
        );
        assert!(unit.value("Service", "RestartSec").is_some());
        assert!(unit.value("Unit", "StartLimitIntervalSec").is_some());
        assert!(unit.value("Unit", "StartLimitBurst").is_some());
        assert!(unit.value("Service", "ExecReload").is_some());
    }
}

/// fanotify_init(FAN_UNLIMITED_QUEUE) and fanotify_mark(FAN_MARK_FILESYSTEM)
/// need CAP_SYS_ADMIN, and the bounding set is the ceiling.
#[test]
fn system_unit_keeps_the_capabilities_fanotify_needs() {
    let unit = load(false);
    let caps: Vec<String> = unit
        .value("Service", "CapabilityBoundingSet")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    for cap in [
        "CAP_SYS_ADMIN",
        "CAP_FOWNER",
        "CAP_SYS_PTRACE",
        "CAP_DAC_OVERRIDE",
        // A plugin's `user =` drops privileges in the child before exec.
        "CAP_SETUID",
        "CAP_SETGID",
    ] {
        assert!(caps.iter().any(|c| c == cap), "{cap} missing: {caps:?}");
    }
    // No permission-event capability: the code never uses FAN_CLASS_PERM.
    assert!(
        !caps.iter().any(|c| c == "CAP_FANOTIFY_ACCESS_PERMISSIONS"),
        "CAP_FANOTIFY_ACCESS_PERMISSIONS is not needed and must not be granted"
    );
    // A system unit declares who it runs as.
    assert_eq!(unit.value("Service", "User").as_deref(), Some("root"));
    assert_eq!(
        unit.value("Service", "Group").as_deref(),
        Some("preload-ng")
    );
    assert_eq!(
        unit.value("Service", "StateDirectory").as_deref(),
        Some("preload-ng")
    );
    assert_eq!(
        unit.value("Service", "RuntimeDirectory").as_deref(),
        Some("preload-ng")
    );
}

/// The unit names the installed binary, not a crate path.
#[test]
fn system_unit_starts_the_installed_binary_with_an_explicit_state_path() {
    let unit = load(false);
    let exec = unit.value("Service", "ExecStart").unwrap_or_default();
    assert!(
        exec.starts_with("/usr/local/bin/preload-ng"),
        "ExecStart must be the installed binary, got {exec}"
    );
    assert!(
        exec.contains("--state"),
        "ExecStart must pin the state path: {exec}"
    );
}

/// `--prefix` support: the installed unit must name the binary where the
/// install actually put it, otherwise the service fails at start.
#[test]
fn execstart_follows_the_install_prefix() {
    let text = xtask::packaging::unit_text_for_install(
        false,
        std::path::Path::new("/opt/preload-ng/bin/preload-ng"),
    )
    .expect("the packaged system unit has an ExecStart");
    let unit = UnitFile::parse(&text);
    let exec = unit.value("Service", "ExecStart").expect("ExecStart");
    assert!(
        exec.starts_with("/opt/preload-ng/bin/preload-ng"),
        "ExecStart must name the installed path, got {exec}"
    );
    assert!(
        exec.contains("--state"),
        "rewriting ExecStart must keep the arguments: {exec}"
    );
    // The rewrite must not invent a unit that fails its own audit.
    assert!(
        xtask::packaging::audit_system_unit(&unit).is_empty(),
        "the rewritten unit must still pass the audit"
    );
}

/// The repository copy names the default prefix, so the documentation, the
/// audit and `install --dry-run` all describe the same path.
#[test]
fn packaged_unit_names_the_default_prefix() {
    let unit = load(false);
    let exec = unit.value("Service", "ExecStart").expect("ExecStart");
    assert!(
        exec.starts_with("/usr/local/bin/preload-ng"),
        "docs/packaging.md documents /usr/local as the default prefix: {exec}"
    );
}

fn fixture() -> UnitFile {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/8fc2bee4.service");
    UnitFile::parse(&std::fs::read_to_string(path).unwrap())
}

/// The unit of commit 8fc2bee4 is kept as a fixture, and the audit must reject
/// every one of its hardening choices. Pinning the bad shape as a failing test
/// is what keeps it from coming back.
#[test]
fn the_8fc2bee4_unit_is_rejected() {
    let problems = audit_for_flavour(&fixture(), false);
    let text = problems.join("\n");
    for expected in [
        "ProtectProc",
        "DynamicUser",
        "IOSchedulingClass",
        "CPUScheduling",
        "deny-list",
        "fanotify_init",
        "mincore",
        "Nice",
    ] {
        assert!(
            text.contains(expected),
            "the audit must reject {expected} in the 8fc2bee4 unit, got:\n{text}"
        );
    }
}
