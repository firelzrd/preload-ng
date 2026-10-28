//! Downgrade guard of `cargo xtask install`.
//!
//! The accident this prevents is concrete: 0.3.5 is installed at
//! /usr/local/bin/preload-ng, an older tree is built, and an install overwrites
//! the newer binary. The older binary cannot open the state database the newer
//! one wrote, so the user loses the learned model.

use std::cmp::Ordering;
use std::path::PathBuf;
use xtask::install::{
    BinaryDecision, ExistingBinary, Version, compare_versions, decide_binary, parse_version,
};

fn existing(sha: &str, version: Option<Version>) -> ExistingBinary {
    ExistingBinary {
        path: PathBuf::from("/usr/local/bin/preload-ng"),
        sha256: sha.to_string(),
        version,
    }
}

#[test]
fn parses_the_version_line_the_product_prints() {
    assert_eq!(
        parse_version("preload-ng 0.3.5"),
        Some(Version::new(0, 3, 5)),
        "the shipped --version line is `preload-ng <semver>`"
    );
    assert_eq!(parse_version("cli 0.3.4"), Some(Version::new(0, 3, 4)));
    assert_eq!(parse_version("0.3.5"), Some(Version::new(0, 3, 5)));
    let dirty =
        parse_version("preload-ng 0.3.5-dirty").expect("a git suffix must not defeat the parse");
    assert_eq!((dirty.major, dirty.minor, dirty.patch), (0, 3, 5));
    assert_eq!(dirty.to_string(), "0.3.5-dirty");
    assert_eq!(
        parse_version("0.3.5+abc"),
        Some(Version::new(0, 3, 5)),
        "build metadata does not count"
    );
    assert_eq!(
        parse_version("preload-ng"),
        None,
        "no version is not version 0"
    );
    assert_eq!(
        parse_version("0.3"),
        None,
        "two components are not a triple"
    );
    assert_eq!(parse_version("0.3.5.1"), None);
}

#[test]
fn version_ordering_is_numeric_not_lexicographic() {
    assert_eq!(
        compare_versions(&Version::new(0, 3, 10), &Version::new(0, 3, 9)),
        Ordering::Greater,
        "`0.3.10` > `0.3.9`: a string compare would get this backwards"
    );
    assert_eq!(
        compare_versions(&Version::new(1, 0, 0), &Version::new(0, 9, 9)),
        Ordering::Greater
    );
    assert_eq!(
        compare_versions(&Version::new(0, 3, 5), &Version::new(0, 3, 5)),
        Ordering::Equal
    );
}

#[test]
fn nothing_installed_is_a_plain_install() {
    assert_eq!(
        decide_binary(None, "aaa", Version::new(0, 3, 5), false),
        BinaryDecision::Install
    );
}

#[test]
fn identical_sha256_is_no_work() {
    let here = existing("aaa", Some(Version::new(0, 3, 5)));
    assert_eq!(
        decide_binary(Some(&here), "aaa", Version::new(0, 3, 5), false),
        BinaryDecision::UpToDate
    );
}

#[test]
fn a_newer_installation_blocks_an_older_build() {
    let installed = existing("d3fd6f5f", Some(Version::new(0, 3, 5)));
    let decision = decide_binary(Some(&installed), "built", Version::new(0, 3, 4), false);
    let BinaryDecision::Refuse(why) = decision else {
        panic!("0.3.4 must not overwrite 0.3.5, got {decision:?}");
    };
    assert!(why.contains("downgrade"), "{why}");
    assert!(why.contains("0.3.5") && why.contains("0.3.4"), "{why}");
    assert!(
        why.contains("--force"),
        "the message must say how to override: {why}"
    );
}

#[test]
fn a_newer_build_is_allowed() {
    let installed = existing("d3fd6f5f", Some(Version::new(0, 3, 4)));
    assert_eq!(
        decide_binary(Some(&installed), "built", Version::new(0, 3, 5), false),
        BinaryDecision::Install,
        "upgrades are the normal case and must not need --force"
    );
}

#[test]
fn same_version_different_build_is_refused_without_force() {
    let installed = existing("d3fd6f5f", Some(Version::new(0, 3, 5)));
    let decision = decide_binary(Some(&installed), "built", Version::new(0, 3, 5), false);
    assert!(
        matches!(decision, BinaryDecision::Refuse(_)),
        "equal version with a different sha256 is a foreign build: {decision:?}"
    );
}

#[test]
fn an_unparsable_version_is_refused() {
    let installed = existing("d3fd6f5f", None);
    let BinaryDecision::Refuse(why) =
        decide_binary(Some(&installed), "built", Version::new(0, 3, 5), false)
    else {
        panic!("an unknown binary must not be overwritten silently");
    };
    assert!(why.contains("--force"), "{why}");
}

#[test]
fn force_overrides_the_guard_and_says_so() {
    let installed = existing("d3fd6f5f", Some(Version::new(0, 3, 5)));
    assert_eq!(
        decide_binary(Some(&installed), "built", Version::new(0, 3, 4), true),
        BinaryDecision::InstallForced
    );
    assert_eq!(
        decide_binary(Some(&installed), "built", Version::new(0, 3, 5), true),
        BinaryDecision::InstallForced
    );
    // --force never overrides "identical": there is nothing to write.
    assert_eq!(
        decide_binary(Some(&installed), "d3fd6f5f", Version::new(0, 3, 5), true),
        BinaryDecision::UpToDate
    );
}

/// Pre-releases rank below their release and in semver order among themselves. Dropping
/// them made beta1 and beta2 "the same version", and installing beta2 needed `--force`.
#[test]
fn pre_releases_follow_semver_precedence() {
    let v = |s: &str| parse_version(s).unwrap();
    assert!(v("0.4.0-beta1") < v("0.4.0-beta2"));
    assert!(v("0.4.0-beta2") < v("0.4.0"));
    assert!(v("0.3.5") < v("0.4.0-beta1"));
    assert!(
        v("0.4.0-rc.2") < v("0.4.0-rc.10"),
        "numeric identifiers compare as numbers"
    );
    assert!(
        v("0.4.0-1") < v("0.4.0-alpha"),
        "numeric below alphanumeric"
    );
    assert!(
        v("0.4.0-alpha") < v("0.4.0-alpha.1"),
        "a prefix ranks below"
    );
    assert_eq!(
        parse_version("0.4.0-"),
        None,
        "an empty identifier is not a version"
    );

    let installed = existing("beta1", Some(v("0.4.0-beta1")));
    assert_eq!(
        decide_binary(Some(&installed), "beta2", v("0.4.0-beta2"), false),
        BinaryDecision::Install,
        "beta2 over beta1 is an upgrade"
    );
    let installed = existing("beta2", Some(v("0.4.0-beta2")));
    assert!(matches!(
        decide_binary(Some(&installed), "beta1", v("0.4.0-beta1"), false),
        BinaryDecision::Refuse(_)
    ));
}
