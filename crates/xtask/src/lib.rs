#![deny(unsafe_code)]

//! `cargo xtask install` and `cargo xtask uninstall`.
//!
//! The rules that decide what may be installed live in Rust, not in a shell
//! script, so they are testable. `scripts/install.sh` and `scripts/uninstall.sh`
//! are thin wrappers that call these subcommands and add no policy of their own.
//!
//! Design rules, each one measured on the host described in docs/packaging.md:
//!
//! * A unit is audited before it is written (`packaging::audit_for_flavour`).
//!   `ProtectProc`, `DynamicUser`, `IOScheduling=`/`CPUScheduling=`, a
//!   `SystemCallFilter=~` deny-list and a missing `mincore`/`fanotify_init`/
//!   `fanotify_mark` allow-list are refused, because each of them silently
//!   disables fanotify, the `/proc` observation, the process's own priority
//!   control, or the learned database.
//! * An existing installation is never overwritten by surprise: the sha256 and
//!   the `--version` of the installed binary are read first, and a newer
//!   installation (or one that cannot be identified) aborts unless `--force`.
//! * Nothing is enabled, started, stopped, or deleted by default. The paths are
//!   printed first.
//! * The learned database is only touched by `--purge`, and `--purge` asks for
//!   the literal word on standard input.

pub mod install;
pub mod packaging;
pub mod uninstall;
