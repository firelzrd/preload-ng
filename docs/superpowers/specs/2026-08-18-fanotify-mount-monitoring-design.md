# Restructuring fanotify mount monitoring

Date: 2026-08-18
Status: Draft (not committed)
Related: PR firelzrd/preload-ng#1 "Monitor mounted filesystems with fanotify"

> **Correction (2026-08-19)**: Premise I4 of this document, "`fanotify_mark` accepts
> an O_PATH dirfd as is (there is no check in `fanotify_user.c` that rejects `FMODE_PATH`)",
> is **wrong**. The check is not on the fanotify side but inside `fdget()`:
> `fanotify_find_path` resolves the dirfd with `fdget()`
> (`fs/notify/fanotify/fanotify_user.c:1017`), and `fdget()` is
> `__fget_light(fd, FMODE_PATH)` (`fs/file.c:1135`), which rejects files with
> `f_mode & FMODE_PATH` (`fs/file.c:1123`). So passing an fd opened with O_PATH
> always makes `fanotify_mark` return `EBADF`. Confirmed on a real Linux 6.12 machine:
> `fanotify_mark(9, FAN_MARK_ADD|FAN_MARK_FILESYSTEM, FAN_OPEN, 11, NULL) = -1 EBADF`.
> The current implementation opens with O_RDONLY, and the FUSE blocking countermeasure
> has been changed to moving the open onto a throwaway thread with a time limit.
> See `2026-08-19-observability-tui-bench-design.md` for details.

## Background

`FanotifyWatcher` places a `FAN_MARK_FILESYSTEM` mark only on `/` (`crates/orchestrator/src/observation/fanotify_watcher.rs:56-72`). `FAN_MARK_FILESYSTEM` is a per-superblock mark, so no events at all arrive from mounts on other devices (a Steam library on an external SSD, an NTFS drive under `/media`, snap squashfs images, and so on). PR #1 is a proposal that raised this problem, and its motivation is sound.

Measurements on the verification environment (the machine this design was written on) confirm it: an external NTFS drive is mounted at `8:2 /media/user/Données` while the root is `259:2 ext4`, and with the current implementation this drive is not observed.

A separate review of the PR #1 implementation raised 15 points. This design aims to resolve them structurally rather than fixing each point individually.

## Verified facts

The basis for implementation decisions. All confirmed in this repository or on a real machine.

1. `MapSeen` from fanotify also goes through `policy.allow_map()` at `crates/orchestrator/src/observation/model_updater.rs:79`. So `SKIP_PREFIXES` in `fanotify_watcher.rs` is not authoritative; it is only a pre-filter for performance.
2. `docs/ADR.md:49-53` defines AdmissionPolicy as "the only place that enforces filters (min size, exeprefix, mapprefix)". Both the current `SKIP_PREFIXES` and PR #1's `should_skip_observed_path` violate this decision.
3. `docs/ADR.md:44` defines as part of the Observation contract that "Paths are sanitized (no deleted/prelink noise)". `procfs_scanner.rs:70` strips `(deleted)`, but the fanotify reader loop does not. An existing contract violation.
4. `MountInfo::from_line` in `procfs-core 0.18.0` only does `PathBuf::from` on mountinfo fields and does not undo octal escapes (`src/process/mount.rs:130-137`). Unescaping is therefore the caller's responsibility, and there is no risk of double decoding. The function is `pub`, so test `MountInfo` values can be built from fixture lines.
5. `/proc/filesystems` classifies pseudo and network filesystems as `nodev`. On the real machine, `fuse`, `overlay`, `cifs`, `smb3`, `tmpfs` and `ecryptfs` are nodev, and `fuseblk`, `squashfs`, `btrfs`, `ntfs3`, `vfat` and `ext4` have a device. The classification PR #1 hand-wrote with a 38-line denylist and special handling of `fuse`/`fuseblk` is one the kernel already has.
6. btrfs has an anonymous block device (`0:xx`) per subvolume. So using only "the major number of majmin is not 0" as the condition excludes a btrfs root.
7. `Fanotify` in `nix 0.31.1` is a struct with a single `OwnedFd`, derives `Send + Sync` automatically, and both `mark(&self, ..)` and `read_events(&self)` take `&self` (`src/sys/fanotify.rs:297-330, 357`). Sharing an `Arc<Fanotify>` across several threads works without extra locking.
8. `nix` exposes `InitFlags::FAN_UNLIMITED_QUEUE` and `OFlag::O_PATH`. The current `Fanotify::init` does not specify `FAN_UNLIMITED_QUEUE`, so the queue length is limited to the default 16384 (`fanotify_watcher.rs:46`).
9. Queue overflow is silently discarded at `fanotify_watcher.rs:135-137`, with no log and no counter.

## Goals

- Include mounts on other devices in what is monitored (the original goal of PR #1).
- Follow devices mounted after startup too (a point PR #1 acknowledged as a limitation).
- Keep unresponsive mounts from stalling daemon startup or event processing.
- Bring the fanotify subsystem back in line with the ADR design (filters only in AdmissionPolicy).
- Make the mount selection logic unit-testable as pure functions.

## Out of scope

- A mechanism to override the fanotify target filesystems in the config file. Since the selection logic is confined to one pure function, adding it later is easy; for now it is deferred as YAGNI.
- Generalising the mount abstraction (the idea of making it `observation/mounts.rs`, usable from procfs_scanner and others). At present the only consumer is fanotify.
- Per-device I/O control on the prefetch side.

## Design

### Selection policy

Replace the 38-entry denylist with 2 rules.

```
mark  <=>  the base type of fs_type is not nodev in /proc/filesystems
       OR  the major number of majmin is not 0
```

The first term rescues btrfs and zfs (fact 6), and the second term rescues mounts like `fuse.ntfs-3g`, whose base type is `fuse` (nodev) but which are backed by a real device. `fuse.sshfs` has a nodev base type and `0:xx`, so it fails both terms and is excluded. The base type is taken up to the first `.`, as in `fuse.ntfs-3g` -> `fuse`.

Add one unconditional rule to this.

```
The superblock backing / is always marked, regardless of the result of the check above
```

This prevents fanotify from being disabled entirely on an overlay root (containers, live ISOs). PR #1 put overlay on its exclusion list, which caused a regression in such environments: zero candidates and `try_new()` returning `None`.

The policy behaves as expected for all 24 mounts in the verification environment. It marks ext4 `/`, vfat `/boot/efi`, ntfs3 `/media/user/Données` and 6 squashfs `/snap/*` mounts, and excludes 2 cifs, 2 fuse.portal, 2 fuse.gvfsd-fuse and the various pseudo filesystems.

Whether zfs is treated as nodev in `/proc/filesystems` is unconfirmed, because the verification environment has no zfs. If it is nodev, combined with an anonymous device it slips through both rules. So a single explicit exception, `ALWAYS_MARK_FS = ["zfs"]`, is kept. If zfs is confirmed not to be nodev on a real machine, this constant becomes a harmless no-op.

### Removing all path filters

Because nodev filesystems are no longer marked, no events arise from `/proc/`, `/sys/`, `/dev/`, `/run/` or `/tmp/` in the first place (all are proc/sysfs/devtmpfs/tmpfs = nodev). `SKIP_PREFIXES` and PR #1's `should_skip_observed_path` become unnecessary, so both are deleted.

This resolves the ADR violation in fact 2. There is also no longer any need to pass configuration to `FanotifyWatcher`, so the signature of `try_new()` can stay as it is.

Adding `/run/media/` and `/run/mnt/` to `mapprefix` (PR #1's changes to `crates/config/src/system.rs` and `docs/config.example.toml`) is adopted. `accept_path` uses longest-prefix match (`admission.rs:89-109`), so `"/run/media/"` (11 characters) beats `"!/run/"` (6 characters) and the result falls on the allow side, as intended. This change is needed because udisks2 on Arch/Fedora-family systems uses `/run/media/$USER/`. Debian/Ubuntu-family `/media/$USER/` is picked up by the default `"/"`, so it already passed.

### Module layout

```
crates/orchestrator/src/observation/fanotify/
├── mod.rs        FanotifyWatcher - spawning, stopping and draining the 2 threads
├── mountinfo.rs  Pure selection functions. No dependency on fanotify at all
├── marks.rs      MountMarker - dedicated thread. Watches mountinfo with POLLPRI and marks the difference
└── reader.rs     Event loop
```

This replaces the current `observation/fanotify_watcher.rs` (about 250 lines). The public API (`FanotifyWatcher::try_new`, `drain`, the `Debug` impl) does not change, so `main.rs` and `procfs_scanner.rs` need no changes.

#### mountinfo.rs

Holds only pure functions that depend neither on fanotify nor on the `Fanotify` type. It has no mountinfo parser of its own and uses `procfs-core`'s `MountInfo::from_line` (fact 4).

- `decode_mount_path(&Path) -> PathBuf` - undoes mountinfo octal escapes (`\040` space, `\011` tab, `\012` newline, `\134` backslash). Values of `0o400` and above are treated as not escapes. Built with `OsString::from_vec`, not `String::from_utf8_lossy` (so that non-UTF-8 paths are not corrupted).
- `NodevSet` - builds the nodev set from the contents of `/proc/filesystems`. Input is taken as `&str`, and reading the file is the caller's responsibility (for test injection).
- `select_mark_targets(&[MountInfo], &NodevSet) -> Vec<MarkTarget>` - applies the selection policy and returns the mark candidates. `MarkTarget { mount_point: PathBuf, expected_dev: u64, fs_type: String }`. `expected_dev` is `majmin` passed through makedev. This function also handles the unconditional `/` rule (the row with `mount_point == "/"` is always included regardless of the check), so the whole policy is testable as a pure function.

#### marks.rs

`MountMarker` holds an `Arc<Fanotify>` and a stop flag and runs on a dedicated thread.

```
notify_fd = open("/proc/self/mountinfo", O_RDONLY|O_CLOEXEC)   // for notification only
marked: FxHashSet<u64>                                          // st_dev of marked superblocks
attempted: FxHashSet<u64>                                       // sbs that failed and are not retried
loop {
    enumerate_and_mark();                    // idempotent
    poll([notify_fd: POLLPRI|POLLERR], 500ms);
    if stop.load() { break }
    // rate limit: at least 1s since the previous enumerate
}
```

`notify_fd` is used only as a notification channel; reading the contents is left to `procfs::process::Process::myself().mountinfo()`. **Always check `revents` from `poll`, and enumerate only when `POLLPRI` or `POLLERR` is set.** Skipping this turns it into what is effectively a polling timer that enumerates on elapsed time alone, so even in a steady state with no mount changes, 9-11 system calls per second and a parse of every mountinfo line would continue forever (this daemon's model update period is 20 seconds, so that is 20-40 times as often). Implemented correctly, the steady state is just 2 polls per second with zero parsing.

When an enumeration is already pending, do not `poll`; just sleep for the remaining time. The `POLLPRI` latch does not clear until read, so nothing is missed. Errors from `poll` are not swallowed: the first one is reported with `warn!` and the loop backs off (swallowing them could spin at 100% CPU). The 500ms poll timeout matches the stop pattern of the existing reader thread and keeps shutdown latency bounded.

The rate-limit check is split out as the pure function `should_enumerate(last: Option<Instant>, now: Instant) -> bool` so that it can be unit-tested without mount privileges.

Processing of each candidate:

```
// expected_dev is majmin passed through makedev. Available before open
if marked.contains(expected_dev) || attempted.contains(expected_dev) { continue }
fd = open(mount_point, O_PATH|O_CLOEXEC|O_DIRECTORY)   // failure -> attempted.insert(expected_dev)
st = fstat(fd)                                         // fstat works even with O_PATH
if st.st_dev != expected_dev { continue }              // over-mount -> skip without recording
fan.mark(FAN_MARK_ADD|FAN_MARK_FILESYSTEM, FAN_OPEN, fd, None)
marked.insert(expected_dev)
```

The check comes before the open so that every mount is not reopened on each mount change. The keys of `marked` and `attempted` are uniformly the `expected_dev` derived from `majmin`. When open fails, `st_dev` is not available, so keying on `st_dev` would make it impossible to record in `attempted`.

A row with `st_dev != expected_dev` is skipped without recording because that location is covered by another mount and the intended superblock was not opened. The covering mount is handled by its own mountinfo row. PR #1 deduplicated by the `majmin` string, so it would open a covered location, mark a different superblock, and then treat the real filesystem as done.

On every enumeration, `attempted` is pruned to keep only the `expected_dev` values currently present in mountinfo. This prevents a device that was removed and plugged back in from staying excluded permanently.

btrfs has a different anonymous device per subvolume but only one superblock, so `fanotify_mark` is called once per subvolume. `FAN_MARK_ADD` is idempotent for the same superblock, so this is harmless, but the count shown in the log is "marked mounts", not "number of superblocks". The field is named `targets`.

#### reader.rs

Moves the current event loop here, with 4 changes.

1. Delete `SKIP_PREFIXES`.
2. Drop paths with a `(deleted)` suffix (restoring the ADR contract of fact 3). Uses the same check as `procfs_scanner.rs:70`.
3. Change from the path-based `std::fs::metadata(&file_path)` to the fd-based `fstat(event.fd())`. Path re-resolution goes away and with it the TOCTOU, and `size`/`device`/`inode` of `FileMeta` come directly from `st_size`/`st_dev`/`st_ino`. For files on FUSE, fetching attributes may still round-trip to the server, so this is a mitigation, not a cure.
4. Overflow accounting. Count the number of times `event.fd()` returns `None` in an `AtomicU64`, and `warn!` at `drain()` time if it has increased.

#### mod.rs

```
FanotifyWatcher::try_new()
 ├ Fanotify::init(FAN_CLOEXEC|FAN_CLASS_NOTIF|FAN_NONBLOCK|FAN_UNLIMITED_QUEUE)
 │    failure -> warn!(?err) -> None
 ├ mark / synchronously (unconditional rule)
 │    failure -> warn!(?err) -> None
 ├ spawn "fanotify-reader"  <- Arc<Fanotify>
 └ spawn "fanotify-marks"   <- Arc<Fanotify>
```

Marking only `/` synchronously is a deliberate design choice. The root always responds, so there is no realistic risk of hanging, and the current failure criterion "if it cannot be marked, fanotify is unusable" stays as is. All other mounts go to the marker thread, so it becomes structurally impossible for startup to block on an unresponsive `fuseblk` or similar. The `marked == 0 -> None` check that PR #1 introduced becomes unnecessary.

Adding `FAN_UNLIMITED_QUEUE` is the first-line countermeasure against queue overflow from monitoring more targets. It requires `CAP_SYS_ADMIN`, but fanotify itself already requires that.

`Drop` sets the stop flag and joins both threads, following the current stop procedure.

### Error handling

| Event | Handling |
|---|---|
| `fanotify_init` fails | `warn!(?err)` -> `None` (unchanged) |
| Marking `/` fails | `warn!(?err)` -> `None` (restores the `?err` lost in PR #1) |
| Marking an individual mount fails (EPERM / ENOSPC) | `warn!(?err, path, fs_type)` |
| Marking an individual mount fails (other) | `debug!` + recorded in `attempted`, not retried |
| Opening an individual mount fails | `debug!` + recorded in `attempted` |
| Reading mountinfo fails | `warn!(?err)` -> wait for the next poll. `/` is already marked, so not fatal |
| Spawning the marker thread fails | `warn!` -> continue with the reader only |
| Queue overflow | `warn!(dropped)` at `drain()` if it has increased |

EPERM and ENOSPC (`/proc/sys/fs/fanotify/max_user_marks` exhausted) are raised to `warn!` because they are the only clue for a user's first report that "the external drive is not prefetched". In PR #1, every individual failure went to `trace!`, so nothing was output by default.

When the first enumeration completes, one line `info!(marked, skipped, failed)` is emitted. From the second time on, it is emitted only when there is a difference.

## Test strategy

### Pure function tests (`mountinfo.rs`, always run in CI)

`select_mark_targets` is table-driven. The fixture is the 24 mountinfo lines measured in the verification environment, as is, plus hand-built cases.

- Multiple btrfs subvolume rows (same superblock, different `majmin`) do not result in duplicate marks
- In a configuration with only an overlay root, the unconditional `/` rule takes effect
- Duplicate bind mounts are folded into one
- `fuse.ntfs-3g` (nodev base type, real device) passes
- `fuse.sshfs`, `cifs`, `overlay` and `tmpfs` are dropped
- `squashfs` (snap) passes
- Multiple btrfs subvolume rows each become candidates (duplicate marks on the same superblock are idempotent, so this is acceptable)

`decode_mount_path`:

- `"/run/media/andy/My\040Games"` -> `/run/media/andy/My Games`
- `"/mnt/Steam\134Library"` -> `/mnt/Steam\Library`
- A trailing incomplete escape `"/mnt/a\04"` is not corrupted
- A non-octal continuation `"\x41"` and `"\089"` containing 8/9 are treated as not escapes
- `"\777"` is not truncated and is treated as not an escape
- Decoding is idempotent
- Paths containing non-UTF-8 byte sequences are not corrupted

`NodevSet`: one case with the measured contents of `/proc/filesystems` as a string fixture. Also add empty input, `nodev` lines only, and no trailing newline.

### Integration tests (`crates/orchestrator/tests/fanotify_integration.rs`)

Read `CapEff` from `/proc/self/status` and return early if `CAP_SYS_ADMIN` is missing. The existing `procfs_integration.rs` uses only `#[cfg(target_os = "linux")]` and there is no precedent for a privilege check, so add one helper. GitHub Actions ubuntu-latest is not root, so these are always skipped in CI; the real coverage comes from the pure function tests.

What is checked: `try_new()` returns `Some`, after the first enumeration a superblock other than `/` is in `marked`, and `drain()` returns observed events.

Detecting over-mounts (not recording rows with `st_dev != expected_dev`) depends on the runtime result of `fstat`, so it cannot be written as a pure function test. Whether to write it as an integration test that stacks a `tmpfs` on an existing mount point, or to make `fstat` injectable, is decided at implementation time.

## Spike items to check before implementation

The verification environment has `CapEff=0`, so the real behaviour of fanotify could not be checked. Before implementation, check the following on an environment with `CAP_SYS_ADMIN`.

1. ~~Whether `fanotify_mark` accepts an `O_PATH` dirfd.~~ **Resolved (2026-08-19, by reading the kernel source).** It does. When `filename == NULL`, `fanotify_find_path` just does `fdget(dfd)` and takes `f_path`, and there is no check anywhere in the file that rejects `FMODE_PATH` (`fs/notify/fanotify/fanotify_user.c:1007-1035`, Linux 6.12.74). The fallback mechanism is unnecessary and was removed.

   However, it turned out that `O_PATH` alone does not avoid blocking. The `fstat` for over-mount verification goes through `vfs_getattr` -> `i_op->getattr`, so on FUSE it waits indefinitely for the server's response when the attribute cache has expired. `fuseblk` is registered without nodev and is always a mark target, so this hits exactly the intended use case (external drives with ntfs-3g / exfat-fuse). As a countermeasure, for targets whose base type is `fuse` / `fuseblk`, over-mount verification is skipped and the value derived from `majmin` is used as is. In addition, the marker thread is not joined in `Drop`.
2. Whether zfs is treated as nodev in `/proc/filesystems`. If it is nodev, combined with an anonymous device it is excluded, so the selection policy needs an explicit exception.
3. Whether `FAN_MARK_FILESYSTEM` on an overlay superblock actually delivers events. If not, the unconditional `/` rule is meaningless on overlay-root environments, but it does less harm than returning `None`.
4. ~~Whether `POLLPRI` on `/proc/self/mountinfo` is set right after a fresh open.~~ **Resolved (2026-08-19, by reading the kernel source).** It is not. `mounts_open_common` assigns `m->poll_event = ns->event` at open time (`fs/proc_namespace.c:276`). And `mounts_poll` updates `m->poll_event = event` at the same time as it reports, so it does not stay set either (same file, `:30-35`). It is a self-clearing latch that returns immediately exactly once per mount event.

   So the original rationale, "a rate limit is needed to avoid the POLLPRI right after a fresh open", was wrong. The rate limit stays, but its purpose becomes keeping enumeration from running excessively during a burst of mount events. Also, `mounts_poll` always returns `EPOLLIN | EPOLLRDNORM` as well, so **POLLIN must not be requested** (it would return immediately every time).

## Handling of PR #1

The `mapprefix` addition in `crates/config/src/system.rs`, `docs/config.example.toml`, and the tests in `crates/orchestrator/src/observation/admission.rs` are adopted as is. These 3 are the changes at the layer that is correct in ADR terms. The text in `README.md` is reused after rewriting the explanation of the selection policy.

The 230 lines of `fanotify_watcher.rs` become something different in this design. Tell the author that the point about mount monitoring is correct and the config changes will be taken in, that the implementation will be replaced with one that uses the kernel's nodev classification, and that following mounts after startup will be included too.

## Scope of impact

- Changed: delete `crates/orchestrator/src/observation/fanotify_watcher.rs` and replace it with the 4 files in `observation/fanotify/`
- Changed: `crates/orchestrator/src/observation/mod.rs` (module declaration only)
- Changed: `crates/config/src/system.rs`, `docs/config.example.toml`, `README.md`
- Added: `crates/orchestrator/tests/fanotify_integration.rs`
- Unchanged: `crates/cli/src/main.rs`, `crates/orchestrator/src/observation/procfs_scanner.rs` (public API unchanged)
