# fanotify Mount Monitoring Rework Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Extend fanotify marks to every local filesystem beyond the root, and follow mount changes after startup.

**Architecture:** Split `observation/fanotify_watcher.rs` into 4 files under `observation/fanotify/`. Confine mount selection to pure functions that use the kernel's nodev classification from `/proc/filesystems`, move marking to a dedicated thread, and apply differences on `POLLPRI` from `/proc/self/mountinfo`. Remove the path filter inside the watcher and return to the ADR design, where AdmissionPolicy is the only filter.

**Tech Stack:** Rust 2024 edition / nix 0.31.1 (fanotify, fs, poll) / procfs 0.18.0 / rustc-hash 2.1.1 / tracing 0.1.44

**Spec:** `docs/superpowers/specs/2026-08-18-fanotify-mount-monitoring-design.md`

## Global Constraints

- Put `#![forbid(unsafe_code)]` at the top of every file, following the existing `fanotify_watcher.rs` and `observation/mod.rs`. Raw `libc` calls are forbidden. Use the safe wrappers in `nix`.
- Do not change the public API. The signatures of `FanotifyWatcher::try_new() -> Option<Arc<Self>>`, `drain(&self, time: u64) -> Vec<ObservationEvent>`, the `Debug` impl and the `Drop` impl stay as they are. `crates/cli/src/main.rs` and `crates/orchestrator/src/observation/procfs_scanner.rs` are not modified, except for the module rename in Task 1.
- Do not add new dependency crates. Do not change `crates/orchestrator/Cargo.toml`. Everything needed is already available from existing dependencies.
- **Format only the files you touched.** The local rustfmt 1.8.0 fails `cargo fmt --check --all` even on
  pristine master (its version differs from the one used for the last formatting). Running `cargo fmt --all`
  reformats the whole workspace and produces a huge unrelated diff. Always name the targets explicitly, in the form
  `rustfmt --edition 2024 <files touched in this task>`.
- **For clippy, check that no new warnings appear.** Even on pristine master,
  `cargo clippy --all-targets --all-features` fails on `clippy::approx_constant` (deny by default) in
  `crates/orchestrator/src/math.rs`, and there are 7 other existing warnings. These are out of scope
  for this work, so do not fix them. Check by filtering on the paths you touched, as in
  `cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify'`,
  and confirm that the output is empty.
- **`cargo-nextest` is not installed in this environment.** Use `cargo test --workspace` for tests.
- Pure-function tests must pass without `CAP_SYS_ADMIN`. Tests that actually hit fanotify skip when the privilege is missing. GitHub Actions ubuntu-latest runs as non-root.
- **Do not commit the specs and plans under `docs/superpowers/` in this session.** Leave them untracked. In each task's commit step, list only code, test and configuration files in `git add`.
- Log level policy: `warn!` for failures the operator can act on, `debug!` for internal state, `trace!` for per-event details. Always attach `?err` to errors.

---

## File Structure

| File | Responsibility |
|---|---|
| `crates/orchestrator/src/observation/fanotify/mod.rs` | `FanotifyWatcher`. Initializing the fanotify group, the synchronous mark on `/`, spawning and stopping the 2 threads, `drain`. |
| `crates/orchestrator/src/observation/fanotify/mountinfo.rs` | Pure selection functions. Device number parsing, mountinfo unescaping, nodev classification, selecting mark candidates. Does not depend on fanotify. |
| `crates/orchestrator/src/observation/fanotify/marks.rs` | `MarkState` (pure difference computation) and `MountMarker` (the thread that watches mountinfo and marks the differences). |
| `crates/orchestrator/src/observation/fanotify/reader.rs` | The fanotify event loop. `EventBuffer`, `FileMeta`, overflow counting. |
| `crates/orchestrator/tests/fanotify_integration.rs` | Integration tests that run only in environments with `CAP_SYS_ADMIN`. |
| `crates/orchestrator/src/observation/mod.rs` | Module declaration changes only. |
| `crates/config/src/system.rs` | Adding `/run/media/` and `/run/mnt/` to the `mapprefix` default. |
| `docs/config.example.toml`, `README.md` | Documentation updates. |

Delete: `crates/orchestrator/src/observation/fanotify_watcher.rs`

---

### Task 1: Module split (behavior-preserving refactor)

Split the existing 251 lines into 2 files. Do not change any behavior at this point. This lays the groundwork that makes the diffs of later tasks easier to read; the reviewer only needs to check here that "behavior has not changed".

**Files:**
- Rename: `crates/orchestrator/src/observation/fanotify_watcher.rs` -> `crates/orchestrator/src/observation/fanotify/mod.rs`
- Create: `crates/orchestrator/src/observation/fanotify/reader.rs`
- Modify: `crates/orchestrator/src/observation/mod.rs:5`, `crates/orchestrator/src/observation/mod.rs:15`
- Modify: `crates/orchestrator/src/observation/procfs_scanner.rs:5`

**Interfaces:**
- Produces: `observation::fanotify::FanotifyWatcher` (re-exported as `observation::FanotifyWatcher`). `reader.rs` exposes `pub(super) struct FileMeta { size: u64, device: u64, inode: u64 }`, `pub(super) struct EventBuffer { maps: FxHashMap<(Arc<Path>, Arc<Path>), FileMeta>, exes: FxHashMap<Arc<Path>, u32> }`, and `pub(super) fn reader_loop(fan: Fanotify, buffer: Arc<Mutex<EventBuffer>>, stop: Arc<AtomicBool>)`.

- [ ] **Step 1: Move the file**

```bash
cd /home/user/Workspace/preload-ng
mkdir -p crates/orchestrator/src/observation/fanotify
git mv crates/orchestrator/src/observation/fanotify_watcher.rs \
       crates/orchestrator/src/observation/fanotify/mod.rs
```

- [ ] **Step 2: Create `reader.rs` and move the event loop and related types into it**

Create `crates/orchestrator/src/observation/fanotify/reader.rs` and cut and paste the following items from `mod.rs`: the `SKIP_PREFIXES` constant, the `FileMeta` struct, the `EventBuffer` struct, and the body of `FanotifyWatcher::reader_loop`. Move `reader_loop` out of the `impl` and make it a free function.

```rust
#![forbid(unsafe_code)]

use rustc_hash::FxHashMap;
use std::os::fd::AsRawFd;
use std::os::linux::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use nix::sys::fanotify::Fanotify;
use tracing::{trace, warn};

pub(super) const SKIP_PREFIXES: &[&str] = &[
    "/proc/",
    "/sys/",
    "/dev/",
    "/tmp/",
    "/run/",
    "/var/run/",
    "/var/lock/",
];

#[derive(Debug, Clone, Copy)]
pub(super) struct FileMeta {
    pub(super) size: u64,
    pub(super) device: u64,
    pub(super) inode: u64,
}

#[derive(Default)]
pub(super) struct EventBuffer {
    pub(super) maps: FxHashMap<(Arc<Path>, Arc<Path>), FileMeta>,
    pub(super) exes: FxHashMap<Arc<Path>, u32>,
}

pub(super) fn reader_loop(
    fan: Fanotify,
    buffer: Arc<Mutex<EventBuffer>>,
    stop: Arc<AtomicBool>,
) {
    // Port the body of the existing fanotify_watcher.rs:105-215 as is.
    // There are no `Self::` references, so no rewriting is needed.
}
```

The body of `reader_loop` uses the pre-move implementation as is. Do not change a single line at this stage.

- [ ] **Step 3: Remove the moved items from `mod.rs` and declare `reader`**

Add `mod reader;` and `use reader::{EventBuffer, FileMeta, reader_loop};` at the top of `mod.rs`. Delete the definitions of `SKIP_PREFIXES`, `FileMeta`, `EventBuffer` and `reader_loop`. Rewrite the thread spawn site (formerly `fanotify_watcher.rs:78`) from `Self::reader_loop(fan, buffer, stop)` to `reader_loop(fan, buffer, stop)`. Clean up the `use` items that are no longer needed (`AsRawFd`, `MetadataExt` and `FxHashMap` moved to `reader.rs`, so they go away from `mod.rs`).

- [ ] **Step 4: Update the module declarations**

Lines 5 and 15 of `crates/orchestrator/src/observation/mod.rs`:

```rust
pub mod fanotify;
```

```rust
pub use fanotify::FanotifyWatcher;
```

`crates/orchestrator/src/observation/procfs_scanner.rs:5`:

```rust
use crate::observation::fanotify::FanotifyWatcher;
```

- [ ] **Step 5: Check that the build and existing tests pass**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo 'no new warnings'
cargo test --workspace
```

Expected: no new clippy warnings. All existing tests PASS.

- [ ] **Step 6: Commit**

```bash
git add crates/orchestrator/src/observation/
git commit -m "refactor: split fanotify watcher into fanotify/{mod,reader}.rs"
```

---

### Task 2: mountinfo.rs - device number parsing and path unescaping

A new file containing only pure functions. It depends neither on fanotify nor on the `Fanotify` type.

**Files:**
- Create: `crates/orchestrator/src/observation/fanotify/mountinfo.rs`
- Modify: `crates/orchestrator/src/observation/fanotify/mod.rs` (only adding `mod mountinfo;`)

**Interfaces:**
- Produces: `pub(super) struct DevId { pub(super) major: u64, pub(super) dev: u64 }`, `pub(super) fn parse_majmin(majmin: &str) -> Option<DevId>`, `pub(super) fn decode_mount_path(path: &Path) -> PathBuf`

- [ ] **Step 1: Write the failing tests**

Create `crates/orchestrator/src/observation/fanotify/mountinfo.rs` and write only the tests first.

```rust
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn majmin_is_parsed_into_device_number() {
        let root = parse_majmin("259:2").expect("valid majmin");
        assert_eq!(root.major, 259);
        assert_eq!(root.dev, nix::sys::stat::makedev(259, 2));

        let anon = parse_majmin("0:52").expect("valid majmin");
        assert_eq!(anon.major, 0);
        assert_eq!(anon.dev, nix::sys::stat::makedev(0, 52));
    }

    #[test]
    fn malformed_majmin_is_rejected() {
        assert!(parse_majmin("").is_none());
        assert!(parse_majmin("8").is_none());
        assert!(parse_majmin("a:b").is_none());
        assert!(parse_majmin("8:").is_none());
        assert!(parse_majmin(":2").is_none());
    }

    #[test]
    fn mountinfo_escapes_are_decoded() {
        assert_eq!(
            decode_mount_path(Path::new("/run/media/andy/My\\040Games")),
            Path::new("/run/media/andy/My Games")
        );
        assert_eq!(
            decode_mount_path(Path::new("/mnt/Steam\\134Library")),
            Path::new("/mnt/Steam\\Library")
        );
        assert_eq!(
            decode_mount_path(Path::new("/mnt/tab\\011sep")),
            Path::new("/mnt/tab\tsep")
        );
    }

    #[test]
    fn paths_without_backslash_are_returned_unchanged() {
        let path = Path::new("/media/user/Données");
        assert_eq!(decode_mount_path(path), path);
    }

    #[test]
    fn incomplete_or_invalid_escapes_are_left_alone() {
        // fewer than 4 bytes left at the end
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\04")), Path::new("/mnt/a\\04"));
        // not octal
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\x41")), Path::new("/mnt/a\\x41"));
        // 8 and 9 are not octal digits
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\089")), Path::new("/mnt/a\\089"));
        // 0o400 and above do not fit in one byte, so they are treated as not an escape
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\777")), Path::new("/mnt/a\\777"));
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\400")), Path::new("/mnt/a\\400"));
        // 0o377 is just inside the boundary
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\377")).as_os_str().len(), 7);
    }

    #[test]
    fn decoding_is_idempotent_for_already_decoded_paths() {
        let once = decode_mount_path(Path::new("/mnt/My\\040Games"));
        let twice = decode_mount_path(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn non_utf8_bytes_survive_decoding() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        // a path that contains the invalid UTF-8 byte 0xFF and also an escape
        let raw = OsString::from_vec(b"/mnt/\xff\\040x".to_vec());
        let decoded = decode_mount_path(Path::new(&raw));
        let expected = OsString::from_vec(b"/mnt/\xff x".to_vec());
        assert_eq!(decoded.as_os_str(), expected.as_os_str());
    }
}
```

- [ ] **Step 2: Check that the tests fail**

Add `mod mountinfo;` to `mod.rs`, then run:

```bash
cargo test -p orchestrator mountinfo 2>&1 | tail -20
```

Expected: compile errors such as `cannot find function 'parse_majmin' in this scope`.

- [ ] **Step 3: Write the implementation**

Place it above the test module in `mountinfo.rs`.

```rust
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// The parsed `major:minor` field of mountinfo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DevId {
    pub(super) major: u64,
    pub(super) dev: u64,
}

/// Converts the mountinfo `major:minor` into a `DevId`.
pub(super) fn parse_majmin(majmin: &str) -> Option<DevId> {
    let (major, minor) = majmin.split_once(':')?;
    let major: u64 = major.parse().ok()?;
    let minor: u64 = minor.parse().ok()?;
    Some(DevId {
        major,
        dev: nix::sys::stat::makedev(major, minor),
    })
}

/// Decodes the octal escapes that mountinfo uses for space, tab, newline and backslash.
///
/// The procfs crate just turns the mountinfo fields into a `PathBuf` as they are and
/// does not unescape them (`MountInfo::from_line` in procfs-core 0.18.0).
/// Unescaping is therefore the caller's responsibility.
pub(super) fn decode_mount_path(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    if !bytes.contains(&b'\\') {
        return path.to_path_buf();
    }

    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match octal_escape(&bytes[index..]) {
            Some(byte) => {
                decoded.push(byte);
                index += 4;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }

    PathBuf::from(OsString::from_vec(decoded))
}

/// If the input starts with an octal escape of the form `\NNN`, decodes it to one byte.
///
/// Values that do not fit in one byte (`\400` and above) are treated as not an escape. The kernel
/// escapes only 4 characters: space, tab, newline and backslash, so the correct
/// behavior is to leave any other sequence as the original bytes.
fn octal_escape(bytes: &[u8]) -> Option<u8> {
    let &[b'\\', high, mid, low, ..] = bytes else {
        return None;
    };
    let digit = |d: u8| matches!(d, b'0'..=b'7').then(|| u16::from(d - b'0'));
    let value = digit(high)? * 64 + digit(mid)? * 8 + digit(low)?;
    u8::try_from(value).ok()
}
```

- [ ] **Step 4: Check that the tests pass**

```bash
cargo test -p orchestrator mountinfo
```

Expected: all 7 PASS.

- [ ] **Step 5: Format and lint**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo 'no new warnings'
```

Expected: no new warnings.

- [ ] **Step 6: Commit**

```bash
git add crates/orchestrator/src/observation/fanotify/
git commit -m "feat(fanotify): add mountinfo device parsing and path unescaping"
```

---

### Task 3: mountinfo.rs - nodev classification and selecting mark candidates

The core of the selection policy. This is where tests are most valuable in this plan.

**Files:**
- Modify: `crates/orchestrator/src/observation/fanotify/mountinfo.rs`

**Interfaces:**
- Consumes: `parse_majmin`, `decode_mount_path` and `DevId` from Task 2
- Produces: `pub(super) struct NodevSet` (`parse(&str) -> Self`, `from_proc() -> Self`, `contains(&self, &str) -> bool`), `pub(super) struct MarkTarget { pub(super) mount_point: PathBuf, pub(super) expected_dev: u64, pub(super) fs_type: String }`, `pub(super) fn select_mark_targets(mounts: &[MountInfo], nodev: &NodevSet) -> Vec<MarkTarget>`

- [ ] **Step 1: Write the failing tests**

Append to `mod tests` in `mountinfo.rs`. The fixture is real data taken from `/proc/self/mountinfo` on a real machine (only the CIFS host name and credentials have been replaced).

```rust
    /// mountinfo taken from a real machine. Includes an ext4 root, EFI, an external NTFS drive,
    /// snap squashfs, CIFS, FUSE and pseudo filesystems.
    const REAL_MOUNTINFO: &str = "\
24 30 0:22 / /sys rw,nosuid,nodev,noexec,relatime shared:7 - sysfs sysfs rw
25 30 0:23 / /proc rw,nosuid,nodev,noexec,relatime shared:13 - proc proc rw
28 30 0:25 / /run rw,nosuid,nodev,noexec,relatime shared:5 - tmpfs tmpfs rw,size=3214152k,mode=755,inode64
30 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,lazytime,discard,errors=remount-ro
45 30 7:0 / /snap/bare/5 ro,nodev,relatime shared:22 - squashfs /dev/loop0 ro,errors=continue
46 30 7:1 / /snap/core24/1643 ro,nodev,relatime shared:23 - squashfs /dev/loop1 ro,errors=continue
110 30 259:1 / /boot/efi rw,relatime shared:38 - vfat /dev/nvme0n1p1 rw,fmask=0077,dmask=0077
1038 30 0:52 / /nas/shared rw,relatime shared:544 - cifs //server/shared rw,vers=3.1.1,username=user
1212 1125 0:57 / /run/user/1000/gvfs rw,nosuid,nodev,relatime shared:657 - fuse.gvfsd-fuse gvfsd-fuse rw,user_id=1000
1637 30 8:2 / /media/user/Données rw,nosuid,nodev,relatime shared:818 - ntfs3 /dev/sda2 rw,uid=1000,windows_names";

    /// An excerpt taken from /proc/filesystems on a real machine.
    const REAL_FILESYSTEMS: &str = "\
nodev\tsysfs
nodev\tproc
nodev\ttmpfs
nodev\tcgroup2
nodev\tfuse
nodev\tfusectl
nodev\toverlay
nodev\tcifs
nodev\tsmb3
nodev\tecryptfs
\tsquashfs
\tfuseblk
\text4
\tbtrfs
\tvfat
\tntfs3";

    fn mounts(text: &str) -> Vec<MountInfo> {
        text.lines()
            .map(|line| MountInfo::from_line(line).expect("valid mountinfo line"))
            .collect()
    }

    fn target_paths(targets: &[MarkTarget]) -> Vec<String> {
        targets
            .iter()
            .map(|t| t.mount_point.display().to_string())
            .collect()
    }

    #[test]
    fn nodev_flags_are_parsed_from_proc_filesystems() {
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        assert!(nodev.contains("tmpfs"));
        assert!(nodev.contains("fuse"));
        assert!(nodev.contains("overlay"));
        assert!(nodev.contains("cifs"));
        assert!(!nodev.contains("ext4"));
        assert!(!nodev.contains("squashfs"));
        assert!(!nodev.contains("fuseblk"));
        assert!(!nodev.contains("btrfs"));
    }

    #[test]
    fn empty_or_malformed_filesystems_input_yields_empty_set() {
        assert!(!NodevSet::parse("").contains("tmpfs"));
        assert!(!NodevSet::parse("nodev").contains("tmpfs"));
        assert!(!NodevSet::parse("\n\n").contains("tmpfs"));
    }

    #[test]
    fn real_mountinfo_selects_disk_backed_filesystems_only() {
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(REAL_MOUNTINFO), &nodev);
        assert_eq!(
            target_paths(&targets),
            vec![
                "/",
                "/snap/bare/5",
                "/snap/core24/1643",
                "/boot/efi",
                "/media/user/Données",
            ]
        );
    }

    #[test]
    fn root_is_marked_even_when_its_filesystem_is_excluded() {
        // a configuration where / is overlay, as in containers and Live ISOs
        let text = "\
1 0 0:31 / / rw,relatime shared:1 - overlay overlay rw,lowerdir=/a,upperdir=/b
2 1 0:25 / /run rw,nosuid shared:5 - tmpfs tmpfs rw,mode=755";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/"]);
    }

    #[test]
    fn block_backed_fuse_is_marked_and_network_fuse_is_not() {
        let text = "\
1 0 8:5 / /mnt/win rw,relatime shared:1 - fuse.ntfs-3g /dev/sda5 rw,user_id=0
2 0 0:60 / /mnt/remote rw,relatime shared:2 - fuse.sshfs user@host:/ rw,user_id=1000
3 0 8:6 / /mnt/exfat rw,relatime shared:3 - fuseblk /dev/sdb1 rw,user_id=0";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/mnt/win", "/mnt/exfat"]);
    }

    #[test]
    fn btrfs_subvolumes_each_produce_a_target() {
        // btrfs has an anonymous device per subvolume. There is only one superblock, so
        // this produces duplicate marks, but FAN_MARK_ADD is idempotent and does no harm.
        let text = "\
1 0 0:40 /@ / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,subvol=/@
2 0 0:41 /@home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvol=/@home";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/", "/home"]);
        assert_ne!(targets[0].expected_dev, targets[1].expected_dev);
    }

    #[test]
    fn mount_point_escapes_are_decoded_in_targets() {
        let text =
            "1 0 8:9 / /run/media/andy/My\\040Games rw,relatime shared:1 - ext4 /dev/sdc1 rw";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/run/media/andy/My Games"]);
    }

    #[test]
    fn zfs_is_marked_despite_anonymous_device() {
        let text = "1 0 0:70 / /tank rw,relatime shared:1 - zfs tank rw,xattr";
        let nodev = NodevSet::parse("nodev\tzfs");
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/tank"]);
    }

    #[test]
    fn unparsable_majmin_lines_are_skipped() {
        let text = "1 0 bogus / /mnt/x rw,relatime shared:1 - ext4 /dev/sdd1 rw";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        assert!(select_mark_targets(&mounts(text), &nodev).is_empty());
    }
```

In `mod tests`, add `use procfs::process::MountInfo;` in addition to `use super::*;`.

- [ ] **Step 2: Check that the tests fail**

```bash
cargo test -p orchestrator mountinfo 2>&1 | tail -20
```

Expected: compile errors such as `cannot find type 'NodevSet' in this scope`.

- [ ] **Step 3: Write the implementation**

Append to `mountinfo.rs`.

```rust
use procfs::process::MountInfo;
use rustc_hash::FxHashSet;
use tracing::warn;

/// The nodev set used when `/proc/filesystems` cannot be read.
///
/// An empty set would mark even pseudo filesystems and flood events.
/// Omissions partly reproduce the same failure mode, so in particular do not drop the
/// network filesystems (`cifs`/`smb3`/`nfs`/`nfs4`).
const FALLBACK_NODEV: &[&str] = &[
    "autofs", "bdev", "binfmt_misc", "bpf", "cgroup", "cgroup2", "cifs", "configfs", "debugfs",
    "devpts", "devtmpfs", "ecryptfs", "efivarfs", "fuse", "fusectl", "hugetlbfs", "mqueue", "nfs",
    "nfs4", "overlay", "pipefs", "proc", "pstore", "ramfs", "resctrl", "securityfs", "smb3",
    "sockfs", "sysfs", "tmpfs", "tracefs",
];

/// Filesystems that are registered as nodev but are backed by a real device, so they are always marked.
///
/// zfs uses an anonymous device per dataset, so if it is registered as nodev it
/// slips through both rules. Once it is confirmed on a real machine that it is not nodev,
/// this constant becomes a harmless no-op.
const ALWAYS_MARK_FS: &[&str] = &["zfs"];

/// The set of filesystem names that `/proc/filesystems` classifies as nodev.
#[derive(Debug, Clone, Default)]
pub(super) struct NodevSet(FxHashSet<String>);

impl NodevSet {
    /// Parses the contents of `/proc/filesystems`. Each line is `nodev\t<name>` or `\t<name>`.
    pub(super) fn parse(contents: &str) -> Self {
        let mut set = FxHashSet::default();
        for line in contents.lines() {
            let mut fields = line.split_whitespace();
            if let (Some("nodev"), Some(name)) = (fields.next(), fields.next()) {
                set.insert(name.to_owned());
            }
        }
        Self(set)
    }

    pub(super) fn from_proc() -> Self {
        match std::fs::read_to_string("/proc/filesystems") {
            Ok(contents) => Self::parse(&contents),
            Err(err) => {
                warn!(?err, "failed to read /proc/filesystems; using fallback nodev list");
                Self(FALLBACK_NODEV.iter().map(|s| (*s).to_owned()).collect())
            }
        }
    }

    pub(super) fn contains(&self, fs_type: &str) -> bool {
        self.0.contains(fs_type)
    }
}

/// A mount to put a fanotify mark on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MarkTarget {
    pub(super) mount_point: PathBuf,
    pub(super) expected_dev: u64,
    pub(super) fs_type: String,
}

/// Extracts the base type from a notation with a subtype, such as `fuse.ntfs-3g`.
fn base_fs_type(fs_type: &str) -> &str {
    fs_type.split_once('.').map_or(fs_type, |(base, _)| base)
}

/// Selects the mounts that should be marked.
///
/// The decision consists of 2 rules and 1 exception.
///
/// 1. Mark if the base type is not nodev in `/proc/filesystems`. This keeps filesystems on
///    real disks that use anonymous devices, such as btrfs.
/// 2. Mark if the major number is not 0. This keeps filesystems whose base type is
///    nodev but which are backed by a real block device, such as `fuse.ntfs-3g`.
/// 3. Always mark the filesystem backing `/`, regardless of the result. This prevents fanotify
///    from being disabled entirely when `/` is overlay in containers and Live ISOs.
pub(super) fn select_mark_targets(mounts: &[MountInfo], nodev: &NodevSet) -> Vec<MarkTarget> {
    let mut targets = Vec::new();

    for mount in mounts {
        let Some(dev) = parse_majmin(&mount.majmin) else {
            continue;
        };
        let base = base_fs_type(&mount.fs_type);
        let is_root = mount.mount_point == Path::new("/");

        let keep =
            is_root || ALWAYS_MARK_FS.contains(&base) || !nodev.contains(base) || dev.major != 0;
        if !keep {
            continue;
        }

        targets.push(MarkTarget {
            mount_point: decode_mount_path(&mount.mount_point),
            expected_dev: dev.dev,
            fs_type: mount.fs_type.clone(),
        });
    }

    targets
}
```

- [ ] **Step 4: Check that the tests pass**

```bash
cargo test -p orchestrator mountinfo
```

Expected: 16 PASS, including the 7 from Task 2.

- [ ] **Step 5: Format and lint**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo 'no new warnings'
```

- [ ] **Step 6: Commit**

```bash
git add crates/orchestrator/src/observation/fanotify/mountinfo.rs
git commit -m "feat(fanotify): select mark targets from kernel nodev classification"
```

---

### Task 4: marks.rs - MarkState (pure difference computation)

Extract and test only the marker thread's state machine first. It touches neither fanotify nor I/O.

**Files:**
- Create: `crates/orchestrator/src/observation/fanotify/marks.rs`
- Modify: `crates/orchestrator/src/observation/fanotify/mod.rs` (only adding `mod marks;`)

**Interfaces:**
- Consumes: `MarkTarget` from Task 3
- Produces: `pub(super) struct MarkState` (`Default`, `pending<'a>(&self, &'a [MarkTarget]) -> Vec<&'a MarkTarget>`, `record_marked(&mut self, u64)`, `record_failed(&mut self, u64)`, `retain_present(&mut self, &[MarkTarget])`, `marked_count(&self) -> usize`)

- [ ] **Step 1: Write the failing tests**

```rust
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn target(path: &str, dev: u64) -> MarkTarget {
        MarkTarget {
            mount_point: PathBuf::from(path),
            expected_dev: dev,
            fs_type: "ext4".to_owned(),
        }
    }

    #[test]
    fn all_targets_are_pending_initially() {
        let state = MarkState::default();
        let targets = vec![target("/", 1), target("/home", 2)];
        assert_eq!(state.pending(&targets).len(), 2);
    }

    #[test]
    fn marked_targets_are_not_pending_again() {
        let mut state = MarkState::default();
        let targets = vec![target("/", 1), target("/home", 2)];
        state.record_marked(1);
        let pending = state.pending(&targets);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expected_dev, 2);
        assert_eq!(state.marked_count(), 1);
    }

    #[test]
    fn failed_targets_are_not_retried() {
        let mut state = MarkState::default();
        let targets = vec![target("/mnt/hung", 3)];
        state.record_failed(3);
        assert!(state.pending(&targets).is_empty());
        assert_eq!(state.marked_count(), 0);
    }

    #[test]
    fn unmounted_devices_are_forgotten_so_remounts_are_marked_again() {
        let mut state = MarkState::default();
        state.record_marked(1);
        state.record_failed(3);

        // enumerated with /home and /mnt/hung gone
        let after_unmount = vec![target("/", 1)];
        state.retain_present(&after_unmount);
        assert_eq!(state.marked_count(), 1);

        // plugged back in. The failure record is gone, so it is retried
        let after_remount = vec![target("/", 1), target("/mnt/hung", 3)];
        let pending = state.pending(&after_remount);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expected_dev, 3);
    }

    #[test]
    fn retain_present_drops_marked_devices_that_disappeared() {
        let mut state = MarkState::default();
        state.record_marked(1);
        state.record_marked(2);
        state.retain_present(&[target("/", 1)]);
        assert_eq!(state.marked_count(), 1);
        // 2 is gone, so it becomes a mark target again when it reappears
        assert_eq!(state.pending(&[target("/home", 2)]).len(), 1);
    }
}
```

- [ ] **Step 2: Check that the tests fail**

Add `mod marks;` to `mod.rs`, then run:

```bash
cargo test -p orchestrator marks 2>&1 | tail -20
```

Expected: `cannot find type 'MarkState' in this scope`.

- [ ] **Step 3: Write the implementation**

```rust
use super::mountinfo::MarkTarget;
use rustc_hash::FxHashSet;

/// The state held by the marker thread. All keys are device numbers computed from
/// the mountinfo `major:minor`. When open fails, `st_dev` is not available, so
/// these must be the keys rather than the result of `fstat`.
#[derive(Debug, Default)]
pub(super) struct MarkState {
    marked: FxHashSet<u64>,
    attempted: FxHashSet<u64>,
}

impl MarkState {
    /// Returns the targets that have been neither marked nor failed yet.
    ///
    /// Narrowing down before open avoids reopening every mount on each mount change.
    pub(super) fn pending<'a>(&self, targets: &'a [MarkTarget]) -> Vec<&'a MarkTarget> {
        targets
            .iter()
            .filter(|target| {
                !self.marked.contains(&target.expected_dev)
                    && !self.attempted.contains(&target.expected_dev)
            })
            .collect()
    }

    pub(super) fn record_marked(&mut self, dev: u64) {
        self.marked.insert(dev);
    }

    pub(super) fn record_failed(&mut self, dev: u64) {
        self.attempted.insert(dev);
    }

    /// Drops the records of devices that are not currently mounted.
    ///
    /// Unmounting destroys the superblock and its marks, so keeping the record would mean
    /// a device plugged back in is never marked again. The same applies to failure records:
    /// this keeps a transient failure from becoming a permanent exclusion.
    pub(super) fn retain_present(&mut self, targets: &[MarkTarget]) {
        let present: FxHashSet<u64> = targets.iter().map(|t| t.expected_dev).collect();
        self.marked.retain(|dev| present.contains(dev));
        self.attempted.retain(|dev| present.contains(dev));
    }

    pub(super) fn marked_count(&self) -> usize {
        self.marked.len()
    }
}
```

- [ ] **Step 4: Check that the tests pass**

```bash
cargo test -p orchestrator marks
```

Expected: 5 PASS.

- [ ] **Step 5: Commit**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
git add crates/orchestrator/src/observation/fanotify/
git commit -m "feat(fanotify): add MarkState diff tracking for mount marks"
```

---

### Task 5: marks.rs - the MountMarker thread

The actual open, fstat and mark, and watching `/proc/self/mountinfo` for `POLLPRI`.

**Files:**
- Modify: `crates/orchestrator/src/observation/fanotify/marks.rs`

**Interfaces:**
- Consumes: `NodevSet`, `select_mark_targets` and `MarkTarget` from Task 3, `MarkState` from Task 4
- Produces: `pub(super) enum MarkOutcome { Marked, OverMounted, Failed(Errno) }`, `pub(super) fn mark_one(fan: &Fanotify, target: &MarkTarget, use_o_path: &mut bool) -> MarkOutcome`, `pub(super) fn marker_loop(fan: Arc<Fanotify>, stop: Arc<AtomicBool>)`

- [ ] **Step 1: Write the implementation**

Append to `marks.rs`. Do not write unit tests. They would need `fanotify_mark` and real mount points, so verification is done by the integration tests in Task 8.

```rust
use super::mountinfo::{NodevSet, select_mark_targets};
use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::fanotify::{Fanotify, MarkFlags, MaskFlags};
use nix::sys::stat::{Mode, fstat};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, trace, warn};

/// poll timeout for checking the stop flag.
const POLL_TIMEOUT_MS: u16 = 500;
/// Minimum interval between enumerations. Keeps a POLLPRI that stays raised right after a new open from turning into a busy loop.
const MIN_ENUMERATE_INTERVAL: Duration = Duration::from_secs(1);

/// Opens a mount point.
///
/// `O_PATH` does not invoke the filesystem's open handler, so it does not block even on an unresponsive FUSE
/// filesystem or a filesystem on a dead transport. If the kernel does not accept `O_PATH`
/// for the dirfd of `fanotify_mark`, the caller switches to
/// `O_RDONLY`.
fn open_mount(mount_point: &Path, use_o_path: bool) -> nix::Result<OwnedFd> {
    let mut flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    flags |= if use_o_path {
        OFlag::O_PATH
    } else {
        OFlag::O_RDONLY
    };
    open(mount_point, flags, Mode::empty())
}

/// The result of putting a mark on one mount.
///
/// Representing over-mount as an `Errno` would make it indistinguishable from a real errno,
/// so it is a separate variant. `OverMounted` is not recorded as a failure; once the covering mount goes away,
/// it is retried on the next enumeration.
#[derive(Debug)]
pub(super) enum MarkOutcome {
    Marked,
    OverMounted,
    Failed(Errno),
}

/// Puts `FAN_MARK_FILESYSTEM` on one mount.
///
/// `use_o_path` is carried across calls. If an `O_PATH` dirfd is rejected, retry once
/// with `O_RDONLY`, and keep the flag cleared from then on.
pub(super) fn mark_one(
    fan: &Fanotify,
    target: &MarkTarget,
    use_o_path: &mut bool,
) -> MarkOutcome {
    loop {
        let fd = match open_mount(&target.mount_point, *use_o_path) {
            Ok(fd) => fd,
            Err(err) => return MarkOutcome::Failed(err),
        };

        let stat = match fstat(fd.as_fd()) {
            Ok(stat) => stat,
            Err(err) => return MarkOutcome::Failed(err),
        };
        if stat.st_dev != target.expected_dev {
            // This location is covered by another mount, so the intended superblock was not opened.
            // The covering mount is handled by its own mountinfo line.
            trace!(
                path = %target.mount_point.display(),
                expected = target.expected_dev,
                actual = stat.st_dev,
                "mount point is over-mounted; skipping"
            );
            return MarkOutcome::OverMounted;
        }

        match fan.mark(
            MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
            MaskFlags::FAN_OPEN,
            fd.as_fd(),
            None::<&Path>,
        ) {
            Ok(()) => return MarkOutcome::Marked,
            Err(Errno::EBADF | Errno::EINVAL) if *use_o_path => {
                debug!("fanotify_mark rejected an O_PATH descriptor; falling back to O_RDONLY");
                *use_o_path = false;
                continue;
            }
            Err(err) => return MarkOutcome::Failed(err),
        }
    }
}

/// Watches mountinfo and keeps putting marks on newly appearing filesystems.
pub(super) fn marker_loop(fan: Arc<Fanotify>, stop: Arc<AtomicBool>) {
    let notify_fd = match open(
        Path::new("/proc/self/mountinfo"),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            warn!(?err, "failed to open /proc/self/mountinfo; mount marks will not follow changes");
            return;
        }
    };

    let nodev = NodevSet::from_proc();
    let mut state = MarkState::default();
    let mut use_o_path = true;
    let mut first_pass = true;
    let mut last_enumerate: Option<Instant> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let due = last_enumerate.is_none_or(|at| at.elapsed() >= MIN_ENUMERATE_INTERVAL);
        if due {
            enumerate_and_mark(&fan, &nodev, &mut state, &mut use_o_path, first_pass);
            first_pass = false;
            last_enumerate = Some(Instant::now());
        }

        let mut poll_fds = [PollFd::new(
            notify_fd.as_fd(),
            PollFlags::POLLPRI | PollFlags::POLLERR,
        )];
        let _ = poll(&mut poll_fds, PollTimeout::from(POLL_TIMEOUT_MS));
    }

    trace!("fanotify mount marker loop exited");
}

fn enumerate_and_mark(
    fan: &Fanotify,
    nodev: &NodevSet,
    state: &mut MarkState,
    use_o_path: &mut bool,
    first_pass: bool,
) {
    let mounts = match procfs::process::Process::myself().and_then(|p| p.mountinfo()) {
        Ok(mounts) => mounts,
        Err(err) => {
            warn!(?err, "failed to enumerate mountpoints for fanotify");
            return;
        }
    };

    let targets = select_mark_targets(&mounts.0, nodev);
    state.retain_present(&targets);

    let pending: Vec<MarkTarget> = state.pending(&targets).into_iter().cloned().collect();
    let mut added = 0usize;
    let mut failed = 0usize;

    for target in &pending {
        match mark_one(fan, target, use_o_path) {
            MarkOutcome::Marked => {
                state.record_marked(target.expected_dev);
                added += 1;
                debug!(
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "fanotify filesystem mark added"
                );
            }
            MarkOutcome::OverMounted => {
                // Not recorded, so it is retried on the next enumeration once the covering mount goes away.
            }
            // Missing privileges and the mark limit can be acted on by the operator, so raise them to warn.
            // This is the only clue for a report that "the external drive is not prefetched".
            MarkOutcome::Failed(err @ (Errno::EPERM | Errno::ENOSPC)) => {
                state.record_failed(target.expected_dev);
                failed += 1;
                warn!(
                    ?err,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
            MarkOutcome::Failed(err) => {
                state.record_failed(target.expected_dev);
                failed += 1;
                debug!(
                    ?err,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
        }
    }

    if first_pass || added > 0 || failed > 0 {
        info!(
            targets = state.marked_count(),
            added, failed, "fanotify filesystem marks updated"
        );
    }
}
```

`MarkTarget` is cloned when taken from `pending` because the borrow returned by `state.pending()` conflicts with the mutable borrow of `state.record_marked()`. There are a few dozen targets at most, so this does no harm.

- [ ] **Step 2: Check that the build and lint pass**

```bash
cargo fmt --all
cargo clippy --all-targets --all-features 2>&1 | tail -20
```

Expected: no new warnings. `is_none_or` is stable since Rust 1.82. If the toolchain is older, replace it with `last_enumerate.map_or(true, |at| at.elapsed() >= MIN_ENUMERATE_INTERVAL)`.

- [ ] **Step 3: Check that existing tests are not broken**

```bash
cargo test --workspace
```

- [ ] **Step 4: Commit**

```bash
git add crates/orchestrator/src/observation/fanotify/marks.rs
git commit -m "feat(fanotify): mark all disk-backed mounts and follow mount changes"
```

---

### Task 6: Restructuring mod.rs and hardening reader.rs

The synchronous mark on `/`, `FAN_UNLIMITED_QUEUE`, spawning and stopping the 2 threads, and hardening the event loop.

These two cannot be separated. The signature change of `reader_loop` (adding `Arc<Fanotify>` and `overflows`) must change both the caller and the definition at the same time; changing only one side does not build.

**Files:**
- Modify: `crates/orchestrator/src/observation/fanotify/mod.rs`
- Modify: `crates/orchestrator/src/observation/fanotify/reader.rs`

**Interfaces:**
- Consumes: `marker_loop` from Task 5
- Produces: `FanotifyWatcher { buffer: Arc<Mutex<EventBuffer>>, overflows: Arc<AtomicU64>, stop: Arc<AtomicBool>, handles: Vec<JoinHandle<()>> }`, `pub(super) fn reader_loop(fan: Arc<Fanotify>, buffer: Arc<Mutex<EventBuffer>>, overflows: Arc<AtomicU64>, stop: Arc<AtomicBool>)`

- [ ] **Step 1: Rewrite the struct and fields**

Change `handle: Option<JoinHandle<()>>` to `handles: Vec<JoinHandle<()>>`. Add an overflow counter.

```rust
pub struct FanotifyWatcher {
    buffer: Arc<Mutex<EventBuffer>>,
    overflows: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}
```

Add `std::sync::atomic::AtomicU64` to the `use` items.

- [ ] **Step 2: Rewrite `try_new`**

```rust
    pub fn try_new() -> Option<Arc<Self>> {
        let fan = match Fanotify::init(
            InitFlags::FAN_CLOEXEC
                | InitFlags::FAN_CLASS_NOTIF
                | InitFlags::FAN_NONBLOCK
                | InitFlags::FAN_UNLIMITED_QUEUE,
            EventFFlags::O_RDONLY | EventFFlags::O_CLOEXEC | EventFFlags::O_LARGEFILE,
        ) {
            Ok(f) => f,
            Err(err) => {
                warn!(?err, "fanotify init failed (need CAP_SYS_ADMIN)");
                return None;
            }
        };

        // Only the root is marked synchronously. The root always responds, so there is no risk of a hang,
        // and the decision "if it cannot be marked, fanotify is unusable" can be made here.
        // All other mounts are handled by the marker thread, so an unresponsive
        // filesystem never blocks daemon startup.
        if let Err(err) = mark_root(&fan) {
            warn!(?err, "fanotify mark on / failed");
            return None;
        }

        let fan = Arc::new(fan);
        let buffer = Arc::new(Mutex::new(EventBuffer::default()));
        let overflows = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(2);

        match std::thread::Builder::new()
            .name("fanotify-reader".into())
            .spawn({
                let fan = Arc::clone(&fan);
                let buffer = Arc::clone(&buffer);
                let overflows = Arc::clone(&overflows);
                let stop = Arc::clone(&stop);
                move || reader_loop(fan, buffer, overflows, stop)
            }) {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                warn!(?err, "failed to spawn fanotify reader thread");
                return None;
            }
        }

        match std::thread::Builder::new()
            .name("fanotify-marks".into())
            .spawn({
                let fan = Arc::clone(&fan);
                let stop = Arc::clone(&stop);
                move || marker_loop(fan, stop)
            }) {
            // Not pushed onto handles (detached). See the Drop section below for why.
            Ok(_handle) => {}
            Err(err) => {
                // The root is already marked, so monitoring itself can continue in degraded form.
                warn!(?err, "failed to spawn fanotify mount marker thread; only / is monitored");
            }
        }

        info!("fanotify watcher started");
        Some(Arc::new(Self {
            buffer,
            overflows,
            stop,
            handles,
        }))
    }

    /// Puts a mark on the superblock backing `/`.
    fn mark_root(fan: &Fanotify) -> Result<(), nix::errno::Errno> {
        let root = nix::fcntl::open(
            std::path::Path::new("/"),
            nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )?;
        fan.mark(
            MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
            MaskFlags::FAN_OPEN,
            root.as_fd(),
            None::<&Path>,
        )
    }
```

Put `mark_root` inside `impl FanotifyWatcher` and call it as `Self::mark_root(&fan)`. Add `use std::os::fd::AsFd;`.

- [ ] **Step 3: Add overflow reporting to `drain`**

Insert at the start of `drain`.

```rust
        let dropped = self.overflows.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            warn!(
                dropped,
                "fanotify event queue overflowed; some file opens were not observed"
            );
        }
```

- [ ] **Step 4: Make `Drop` and `Debug` handle multiple threads**

`handles` holds only the reader thread, and **does not hold the marker thread's handle (it is detached)**. If `fstat` blocks on an unresponsive FUSE, the marker thread can get stuck in D state, and joining it would keep shutdown from completing. The reader thread always wakes up from `poll`, so joining it is fine.

```rust
impl Drop for FanotifyWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Do not join the marker thread. If fstat blocks on an unresponsive
        // filesystem, shutdown would never complete.
        // It watches the stop flag, so it exits on its own once the block clears.
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}
```

In the `Debug` impl, add `.field("joinable_threads", &self.handles.len())` after `.field("active", &!self.stop.load(Ordering::Relaxed))`. The marker thread is detached, so it does not appear here.

- [ ] **Step 5: Change the signature and delete `SKIP_PREFIXES`**

Delete the `SKIP_PREFIXES` constant and the following block that uses it, in full.

```rust
                // Skip virtual/temp filesystems.
                let path_str = match file_path.to_str() {
                    Some(s) => s,
                    None => continue,
                };
                if SKIP_PREFIXES.iter().any(|prefix| path_str.starts_with(prefix)) {
                    continue;
                }
```

Pseudo filesystems are not marked in the first place, because of the selection in Task 3, so no events occur for them at all. As in `docs/ADR.md:49-53`, only AdmissionPolicy holds filters.

- [ ] **Step 6: Strip the `(deleted)` suffix**

Place it where the deleted block was. The check is the same as in `procfs_scanner.rs:70`.

```rust
                // ADR Observation contract: paths must be sanitized.
                // Uses the same check as procfs_scanner.rs:70.
                if file_path.to_string_lossy().contains("(deleted)") {
                    continue;
                }
```

- [ ] **Step 7: Replace path-based metadata with fd-based fstat**

```rust
                // Only regular files with nonzero size.
                // stat directly from the fd. The path is not reopened, so there is no TOCTOU,
                // and there are fewer path-resolution syscalls.
                let stat = match nix::sys::stat::fstat(fd) {
                    Ok(stat) => stat,
                    Err(_) => continue,
                };
                if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_size <= 0 {
                    continue;
                }
                let file_meta = FileMeta {
                    size: stat.st_size as u64,
                    device: stat.st_dev,
                    inode: stat.st_ino,
                };
```

Delete the `use` of `std::os::linux::fs::MetadataExt`. `libc` is already a direct dependency, so it can be used as is. `stat.st_size <= 0` has already been checked, so `as u64` is safe.

- [ ] **Step 8: Count overflows**

```rust
                let Some(fd) = event.fd() else {
                    overflows.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
```

- [ ] **Step 9: Support `Arc<Fanotify>`**

`fan.read_events()` and `fan.as_fd()` take `&self`, so they work as is with `fan: Arc<Fanotify>`. Update the function signature and `use std::sync::atomic::AtomicU64;`.

- [ ] **Step 10: Check that the build and tests pass**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo 'no new warnings'
cargo test --workspace
```

Expected: no new warnings, all existing tests PASS. This is the first point where the caller and the definition of `reader_loop` match, so it is expected that the build fails partway through Steps 1 to 9.

- [ ] **Step 11: Commit**

```bash
git add crates/orchestrator/src/observation/fanotify/
git commit -m "feat(fanotify): run marker thread, stat by fd, count queue overflows"
```

---

### Task 7: Configuration and documentation

The part that can be adopted from PR #1. `accept_path` uses longest-prefix match (`crates/orchestrator/src/observation/admission.rs:89-109`), so `"/run/media/"` (11 characters) wins over `"!/run/"` (6 characters) and falls on the allow side, as intended.

**Files:**
- Modify: `crates/config/src/system.rs:66-71`
- Modify: `crates/orchestrator/src/observation/admission.rs` (adding tests)
- Modify: `docs/config.example.toml:32`
- Modify: `README.md:26`

- [ ] **Step 1: Write the failing tests**

Append to `mod tests` in `crates/orchestrator/src/observation/admission.rs`.

```rust
    #[test]
    fn default_policy_allows_desktop_media_mounts_under_run() {
        let config = Config::default();
        let policy = DefaultAdmissionPolicy::new(&config);

        // udisks2 uses /run/media/$USER/ on Arch/Fedora-family systems.
        // "/run/media/" is longer than "!/run/", so the allow side wins.
        assert!(policy.allow_map(Path::new("/run/media/user/library/game.so")));
        assert!(policy.allow_map(Path::new("/run/mnt/library/game.so")));
        // /media/$USER/ on Debian/Ubuntu-family systems is picked up by the default "/".
        assert!(policy.allow_map(Path::new("/media/user/library/game.so")));
        // Everything else under /run is rejected as before.
        assert!(!policy.allow_map(Path::new("/run/user/1000/bus")));
        assert!(!policy.allow_map(Path::new("/run/systemd/units/x")));
    }
```

- [ ] **Step 2: Check that the tests fail**

```bash
cargo test -p orchestrator default_policy_allows_desktop_media_mounts_under_run
```

Expected: FAIL on the `/run/media/...` and `/run/mnt/...` asserts.

- [ ] **Step 3: Change the default configuration**

Insert into the `mapprefix` default in `crates/config/src/system.rs`, right after `"!/run/".into(),`.

```rust
                "/run/media/".into(),
                "/run/mnt/".into(),
```

- [ ] **Step 4: Check that the tests pass**

```bash
cargo test --workspace
```

- [ ] **Step 5: Update the documentation**

`docs/config.example.toml:32`:

```toml
mapprefix = ["!/proc/", "!/sys/", "!/dev/", "!/tmp/", "!/run/", "/run/media/", "/run/mnt/", "/"]
```

Add one line right after the fanotify item in `README.md` (line 26).

```markdown
- **Mounted filesystem monitoring**: `FAN_MARK_FILESYSTEM` covers a single superblock, so watching only `/` misses separate game drives, external disks, and snap packages. The watcher now marks every disk-backed filesystem, using the kernel's own `nodev` classification from `/proc/filesystems` to skip pseudo and network filesystems. It follows `/proc/self/mountinfo` so drives plugged in after startup are picked up without a restart. Desktop mounts under `/run/media/` and `/run/mnt/` are admitted by default.
```

- [ ] **Step 6: Commit**

```bash
git add crates/config/src/system.rs \
        crates/orchestrator/src/observation/admission.rs \
        docs/config.example.toml README.md
git commit -m "feat(config): admit desktop media mounts under /run"
```

---

### Task 8: Integration tests and verification on a real machine

Integration tests that skip without `CAP_SYS_ADMIN`. Also work through the spike items of the spec on a real machine.

**Files:**
- Create: `crates/orchestrator/tests/fanotify_integration.rs`

- [ ] **Step 1: Write the integration tests**

```rust
#![forbid(unsafe_code)]

use orchestrator::observation::FanotifyWatcher;

/// Checks whether this process has CAP_SYS_ADMIN.
///
/// `CapEff` in `/proc/self/status` is a hexadecimal bitmask. CAP_SYS_ADMIN is bit 21.
fn has_cap_sys_admin() -> bool {
    const CAP_SYS_ADMIN: u32 = 21;
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
        .is_some_and(|caps| caps & (1 << CAP_SYS_ADMIN) != 0)
}

/// `#[ignore]` is used because returning early in an unprivileged environment would give "PASS without
/// verifying anything", and a green CI would no longer reflect reality. It runs only when
/// `--ignored` is given explicitly, and fails clearly if the privilege is missing.
#[test]
#[ignore = "requires CAP_SYS_ADMIN; run with: sudo -E cargo test -- --ignored"]
fn fanotify_watcher_starts_and_observes_file_opens() {
    assert!(
        has_cap_sys_admin(),
        "this test requires CAP_SYS_ADMIN; run it under sudo"
    );

    let watcher = FanotifyWatcher::try_new().expect("fanotify watcher should start as root");

    // Wait for the marker thread's first enumeration and mount scan to finish.
    std::thread::sleep(std::time::Duration::from_secs(2));

    // The open has to come from a process other than this one, so have a child process read.
    let status = std::process::Command::new("/bin/cat")
        .arg("/proc/version")
        .stdout(std::process::Stdio::null())
        .status()
        .expect("spawn cat");
    assert!(status.success());

    std::thread::sleep(std::time::Duration::from_millis(500));

    let events = watcher.drain(0);
    assert!(
        !events.is_empty(),
        "expected fanotify to observe at least one file open"
    );
}

#[test]
#[ignore = "requires CAP_SYS_ADMIN; run with: sudo -E cargo test -- --ignored"]
fn watcher_reports_joinable_thread_count_in_debug() {
    assert!(
        has_cap_sys_admin(),
        "this test requires CAP_SYS_ADMIN; run it under sudo"
    );
    let watcher = FanotifyWatcher::try_new().expect("fanotify watcher should start as root");
    let rendered = format!("{watcher:?}");
    assert!(rendered.contains("joinable_threads: 1"), "got: {rendered}");
}
```

`/proc/version` is on procfs, which is nodev, so it is not a mark target. The open of the `cat` binary itself (`/bin/cat`, on the root) is observed.

- [ ] **Step 2: Check that the tests are reported as ignored in an unprivileged environment**

```bash
cargo test -p orchestrator --test fanotify_integration 2>&1 | tail -10
```

Expected: both `ignored` (shown as `0 passed; 0 failed; 2 ignored`). It is important that they are not reported as PASS,
so that a green CI does not give the false impression that "fanotify was verified".

- [ ] **Step 3: Actually run them in a privileged environment**

```bash
cargo build --tests
sudo -E env "PATH=$PATH" cargo test -p orchestrator --test fanotify_integration \
     -- --ignored --nocapture 2>&1 | tail -30
```

Expected: 2 PASS. The log shows `fanotify filesystem marks updated targets=N added=N failed=0`.
If `sudo` is forgotten, they fail clearly with `this test requires CAP_SYS_ADMIN`.

- [ ] **Step 4: Check the spike items on a real machine**

Run the daemon briefly with `RUST_LOG=debug` and work through the unverified items in the spec.

```bash
sudo -E RUST_LOG=orchestrator=debug cargo run -p cli -- --no-persist --no-prefetch 2>&1 | head -60
```

What to check:

1. **Whether `O_PATH` works** - If `fanotify_mark rejected an O_PATH descriptor` does not appear, `O_PATH` is usable. If it appears, the fallback is working; note this in the relevant part of the spec.
2. **Mark targets** - Whether the list of `fanotify filesystem mark added` matches the real-disk rows of `findmnt -o SOURCE,TARGET,FSTYPE`. In particular, snap squashfs and external drives must be included.
3. **Hotplug** - With the daemon running, plug in a USB drive and check that `fanotify filesystem marks updated added=1` appears within a few seconds. After unplugging and plugging it back in, it must be marked again (verifies `retain_present`).
4. **`POLLPRI` behavior** - `fanotify filesystem marks updated` must not appear repeatedly when there are no mount changes. If it does, the rate limit is not working and `MIN_ENUMERATE_INTERVAL` needs revisiting.
5. **zfs** - If an environment with zfs is available, check with `grep zfs /proc/filesystems` whether it is nodev, and if it is not nodev, remove `"zfs"` from `ALWAYS_MARK_FS` in `mountinfo.rs`.

- [ ] **Step 5: Commit**

```bash
git add crates/orchestrator/tests/fanotify_integration.rs
git commit -m "test(fanotify): add privileged integration tests"
```

---

## Post-implementation checks

```bash
rustfmt --edition 2024 --check crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify'
cargo test --doc --all-features --workspace
cargo test --workspace
```

Check formatting and clippy only on the files touched in this work. The workspace-wide
`cargo fmt --check --all` and `cargo clippy --all-targets --all-features` fail even on pristine master,
so they cannot be used as a pass/fail indicator (toolchain version drift). File this existing inconsistency
as a separate issue.
The 2 tests in `fanotify_integration.rs` are `#[ignore]`, so they do not run in CI. Run
`sudo -E cargo test -p orchestrator --test fanotify_integration --run-ignored all` separately
in a privileged environment.

The specs and plans under `docs/superpowers/` are left untracked. Do not include them in commits.
