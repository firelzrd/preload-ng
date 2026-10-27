#![deny(unsafe_code)]

//! `cargo xtask install` / `cargo xtask uninstall`.
//!
//! The rules that decide *what may be installed* live here, not in a shell
//! script, so they are testable. `scripts/install.sh` and
//! `scripts/uninstall.sh` are thin wrappers that only call these
//! subcommands.
//!
//! Design rules, all of them measured on the host described in
//! docs/packaging.md:
//!
//! * The unit is audited before it is written (see [`audit_unit`]). A unit
//!   with `ProtectProc`, `DynamicUser`, an `IOScheduling=`/`CPUScheduling=`
//!   line, or a `SystemCallFilter=~` deny-list is refused outright, because
//!   each of them silently disables fanotify, the `/proc` observation, the
//!   process's own priority control, or the learned database.
//! * An existing installation is never overwritten by surprise: the sha256 and
//!   `--version` of the installed binary are read first, and a newer
//!   installation (or an unrecognisable one) aborts unless `--force`.
//! * Nothing is enabled, started, stopped, or deleted by default. The user
//!   sees the exact list of paths first.
//! * The learned database is only touched by `--purge`, and `--purge` asks for
//!   the literal word on standard input.

pub mod install;
pub mod packaging;
