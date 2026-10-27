//! Path resolution of `cargo xtask uninstall`.
//!
//! The dangerous direction is an uninstall that deletes the learned database.
//! These tests pin the removal list: program files only, and `--purge` limited
//! to the two directories that are preload-ng's own, with no parent and no
//! wildcard.

use std::path::PathBuf;
use xtask::uninstall::{PURGE_CONFIG_DIR, PURGE_STATE_DIR, Targets, resolve_targets};

fn sorted(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = paths.to_vec();
    out.sort();
    out
}

fn system_targets(purge: bool) -> Targets {
    resolve_targets(
        &PathBuf::from("/usr/local"),
        &PathBuf::from("/etc/systemd/system"),
        false,
        purge,
    )
}

#[test]
fn program_files_are_the_binary_the_unit_and_its_drop_ins() {
    let targets = system_targets(false);
    assert_eq!(
        sorted(&targets.all_removals()),
        sorted(&[
            PathBuf::from("/usr/local/bin/preload-ng"),
            PathBuf::from("/etc/systemd/system/preload-ng.service"),
            PathBuf::from("/etc/systemd/system/preload-ng.service.d"),
        ]),
        "the removal list is fixed and short: {targets:?}"
    );
    assert_eq!(targets.unit_name, "preload-ng.service");
}

#[test]
fn purge_targets_are_only_the_state_dir_and_the_config_dir() {
    let targets = system_targets(true);
    let mut expected = vec![
        PathBuf::from("/var/lib/preload-ng"),
        PathBuf::from("/etc/preload-ng"),
    ];
    expected.sort();
    let mut got = targets.purge_dirs.clone();
    got.sort();
    assert_eq!(
        got, expected,
        "purge must touch nothing else: {:?}",
        targets.purge_dirs
    );
    assert_eq!(PURGE_STATE_DIR, "/var/lib/preload-ng");
    assert_eq!(PURGE_CONFIG_DIR, "/etc/preload-ng");
}

#[test]
fn purge_list_is_a_subset_of_the_two_owned_directories() {
    let targets = system_targets(true);
    for path in &targets.purge_dirs {
        assert!(
            path == std::path::Path::new(PURGE_STATE_DIR)
                || path == std::path::Path::new(PURGE_CONFIG_DIR),
            "purge escaped its two allowed directories: {}",
            path.display()
        );
        assert!(path.is_absolute());
        assert_ne!(path, std::path::Path::new("/"), "never a filesystem root");
        assert_ne!(path, std::path::Path::new("/var"), "never a parent");
        assert_ne!(path, std::path::Path::new("/etc"), "never a parent");
    }
    // Program files are never inside a purge directory.
    for file in &targets.remove_files {
        for dir in &targets.purge_dirs {
            assert!(
                !file.starts_with(dir),
                "program file {} lives inside purge directory {}",
                file.display(),
                dir.display()
            );
        }
    }
}

#[test]
fn without_purge_nothing_is_purged() {
    assert!(
        system_targets(false).purge_dirs.is_empty(),
        "the default keeps the learned database"
    );
}

#[test]
fn prefix_and_unit_dir_are_honoured() {
    let targets = resolve_targets(
        &PathBuf::from("/home/user/.local"),
        &PathBuf::from("/home/user/.config/systemd/user"),
        true,
        false,
    );
    assert_eq!(
        sorted(&targets.all_removals()),
        sorted(&[
            PathBuf::from("/home/user/.local/bin/preload-ng"),
            PathBuf::from("/home/user/.config/systemd/user/preload-ng@user.service"),
            PathBuf::from("/home/user/.config/systemd/user/preload-ng@user.service.d"),
        ]),
        "{targets:?}"
    );
    assert_eq!(targets.unit_name, "preload-ng@user.service");
}

#[test]
fn a_custom_prefix_never_leaks_into_the_purge_list() {
    let targets = resolve_targets(
        &PathBuf::from("/opt/preload-ng"),
        &PathBuf::from("/etc/systemd/system"),
        false,
        true,
    );
    assert!(
        !targets
            .purge_dirs
            .iter()
            .any(|p| p.starts_with("/opt/preload-ng")),
        "{:?}",
        targets.purge_dirs
    );
}
