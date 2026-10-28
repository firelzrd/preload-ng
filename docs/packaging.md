# Packaging and installation

preload-ng is installed with `cargo xtask install`, defined in
`crates/xtask/src/install.rs`. The unit files are `packaging/preload-ng.service`
(system) and `packaging/preload-ng@user.service` (user). `scripts/install.sh`
and `scripts/uninstall.sh` are thin wrappers around the xtask subcommands; the
logic is Rust so that it is testable (`crates/xtask/tests/unit_audit.rs`,
`version_guard.rs`, `uninstall_paths.rs`).

Every line of the unit files is a measurement. The host they were verified on
is Zorin OS 17.3 (Ubuntu 22.04 base), systemd 249, kernel 6.12.74-cachyos,
block layer elevator ADIOS 3.3.0.

## Install

```sh
cargo build --release -p cli        # produces target/release/cli
cargo xtask install --dry-run       # prints every decision, writes nothing
cargo xtask install                 # writes files; enables nothing, starts nothing
sudo systemctl daemon-reload
sudo systemctl enable preload-ng.service
sudo systemctl start preload-ng.service
```

Options:

| Option | Meaning |
| --- | --- |
| `--prefix PATH` | Install prefix. Default `/usr/local`, so the binary is `/usr/local/bin/preload-ng`. |
| `--unit-dir DIR` | Unit directory. Default `/etc/systemd/system`; `/usr/lib/systemd/system` is detected and mentioned, never written to. |
| `--user` | Install `packaging/preload-ng@user.service` into `$XDG_CONFIG_HOME/systemd/user`. |
| `--dry-run` | Print the plan (target paths, copy source/destination, unit destination, everything it would do) and write nothing. |
| `--force` | Required to overwrite a newer, an equal-version-different-build, or an unrecognisable installation. |

The install prefix and the unit must agree: `ExecStart` names
`/usr/local/bin/preload-ng`. If you install with `--prefix /opt/preload-ng`,
edit the installed unit's `ExecStart` to `/opt/preload-ng/bin/preload-ng`; the
install prints the destination, and `systemd-analyze verify` reports a binary
that is not where the unit says it is.

`cargo xtask install` deliberately does not run `systemctl enable` or
`systemctl start`. Running a root daemon that marks every filesystem with
fanotify is a decision the operator makes, not a side effect of copying a file.
The command prints the commands to run, in order.

## What the install checks, in order

1. **systemd present** (`/run/systemd/system`, `$XDG_RUNTIME_DIR/systemd` with
   `--user`). If it is not there, a unit cannot be installed and the command
   says so and exits non-zero: use the manual procedure below.
2. **A built binary exists** (`target/release/cli`). It does not build for you.
3. **Existing installation and the downgrade guard**: it reads the sha256 of
   the installed binary and runs its `--version`.
   * identical sha256 → "nothing to do", success;
   * installed version newer than the build → refuses. This is the 0.3.5
     installed / 0.3.4 built accident, and the 0.3.4 binary cannot open the
     state database 0.3.5 wrote;
   * same version, different sha256 → refuses (a foreign build of the same
     version; neither is newer, so `--force` must decide);
   * version unreadable → refuses.
4. **Distribution packages**: it asks `dpkg -s preload-ng` and `pacman -Qi
   preload-ng` and *prints* what it finds. It never touches a package. Two
   copies of this daemon on one machine fight over the state database.
5. **The unit audit**: the unit file to be installed is parsed and audited
   (`audit_system_unit` / `audit_user_unit` in `crates/xtask/src/packaging.rs`).
   A unit that fails is refused, not installed.
6. **The state path warning**: if `persistence.state_path` is not set in the
   config and `~/.cache/preload-ng/state.db` exists, it warns before you start:
   a system service runs as `User=root`, systemd sets no `HOME` for services,
   so that file is invisible to it and the service starts with an empty model.
   Set `state_path`, or use the unit's `StateDirectory=preload-ng`
   (`/var/lib/preload-ng`) and point `state_path` there.
7. **Config**: an existing config is never touched. If there is none,
   `docs/config.example.toml` is copied. Overwriting an existing config needs
   `--force`.
8. `--dry-run` prints all of the above and writes nothing.

## Uninstall

```sh
cargo xtask uninstall --dry-run   # prints the removal list, removes nothing
cargo xtask uninstall             # disable --now, then remove binary/unit/drop-ins
```

Default keeps `/var/lib/preload-ng` (the learned database) and
`/etc/preload-ng`. `--purge` deletes those two directories and only those two;
it warns that the database cannot be restored and requires the literal word
`purge` on standard input. `--yes` skips that prompt for scripted use.
The removal list is printed before anything is removed.

## Why the unit looks the way it does

`SystemCallFilter=@system-service` **plus an allow-list** of
`mincore fanotify_init fanotify_mark`, and **no deny-list**. Measured with
`systemd-analyze syscall-filter`: `fanotify_init` and `fanotify_mark` are
members of `@privileged`, which `@system-service` does not contain, and
`mincore` exists only in `@known`. A deny-list of `~@privileged @resources`
(what the old `8fc2bee4` unit used) removes fanotify entirely, plus
`nice`, `setpriority` and `ioprio_set`, so the daemon cannot even lower its own
priority. It starts, and observation is silently dead.

`Nice=19`, not `Nice=10`. `crates/cli/src/priority.rs` calls `nice(19)`, which
applies to the calling thread only; measured 2026-10-27, the 16 tokio workers
created at startup stayed at the unit's inherited value (16 threads at nice 10
in a 28-thread process). systemd applies `setpriority()` before exec, so
`Nice=19` covers every thread. Verify by thread distribution, not by
`systemctl show -p Nice`:

```sh
for t in /proc/$(systemctl show -p MainPID --value preload-ng)/task/*/stat; do awk '{print $19}' $t; done | sort -n | uniq -c
```

**No `IOSchedulingClass=`, no `IOScheduling=`, no `CPUScheduling=`.** The
elevator on the measured host is ADIOS 3.3.0
(`/sys/block/nvme0n1/queue/scheduler = [adios]`), and ADIOS does not consult
`ioprio` at all: a 30-second 5894 MiB/s read storm at util 74% left the
daemon's own 2.05 MiB/s untouched, which is exactly what "ioprio is ignored"
predicts. Writing `IOScheduling=` into a unit here buys nothing and creates the
belief that I/O priority is protected. The real protection is nice plus the
small total prefetch volume.

**No `ProtectProc=`, no `ProcSubset=`, no `DynamicUser=`.** `ProtectProc=invisible`
removes other users' `/proc/<pid>/maps` and `/proc/<pid>/exe`, which is the
daemon's only source of scored maps: a running executable scores zero.
`DynamicUser=yes` combined with `StateDirectory=` hands `/var/lib/preload-ng`
to a transient uid that stops existing when the unit stops, so the learned
database ends up owned by a uid that is not in `/etc/passwd`.

**Explicit `--state` in `ExecStart`.** systemd sets no `HOME` for services
(confirmed by reading `/proc/<pid>/environ` of `cron` and `sshd`), so a daemon
whose state path is resolved from `HOME`/`XDG_CACHE_HOME` starts with
"in-memory state only" and persists nothing. `--state` is also stronger than
the configured `state_path` (`load_config_from_cli`). `StateDirectory=preload-ng`
creates and owns `/var/lib/preload-ng`; the unit's `StateDirectoryMode=0750`
keeps the learned database unreadable by other accounts.

**Capabilities, each from a call in the code:**
`CAP_SYS_ADMIN` (`fanotify_init(FAN_CLASS_NOTIF|FAN_UNLIMITED_QUEUE)`,
`observation/fanotify/mod.rs:44-48`;
`fanotify_mark(FAN_MARK_ADD|FAN_MARK_FILESYSTEM, FAN_OPEN)`,
`observation/fanotify/marks.rs:228-233`),
`CAP_FOWNER` (`O_NOATIME` open, `prefetch/executor.rs:149`; without it every
non-owned file is EPERM — measured recall 0.3% → 28.6%),
`CAP_SYS_PTRACE` (`/proc/<pid>/exe` readlink and `/proc/<pid>/maps` of other
users under `PTRACE_MODE_READ_FSCREDS`, `observation/procfs_source.rs:31,248`),
`CAP_DAC_OVERRIDE` + `CAP_DAC_READ_SEARCH` (warming other users' 0600 files),
`CAP_SETUID` + `CAP_SETGID` (a plugin's `user =`: the child calls
setgid/setgroups/setuid before exec, which is EPERM without them, so the plugin
never starts; after the drop to a non-zero uid the plugin holds no
capabilities).
`CAP_FANOTIFY_ACCESS_PERMISSIONS` is not granted: the code uses no
`FAN_CLASS_PERM`, `FAN_REPORT_FID` or `FAN_RENAME`.

**Restart policy**: a failing tick or save is logged and counted, and the daemon
keeps running (`PreloadEngine::run_until`, `engine.rs`); what still ends the
process is a startup failure or a panic, since the release profile is
`panic = "abort"`. `Restart=on-failure`, `RestartSec=30`, `StartLimitIntervalSec=3600`,
`StartLimitBurst=5`: it comes back, and a crash loop stops after 5 per hour.

**`Group=preload-ng` and the status socket.** A root daemon binds
`/run/preload-ng/status.sock` at `0600`, unless it runs with a group other than
root: then the socket is `0660` for that group (`crates/cli/src/status_server.rs`).
`Group=preload-ng` is how the unit asks for that, so members of the group can run
`preload-ng top`. The daemon does it at bind time because a fix-up after start
cannot know when the bind happens: an `ExecStartPost` that retried for 5 seconds
gave up while loading the state database delayed the bind by 15, and the socket
stayed `0600`. World-readable is deliberately not used: the snapshot contains the
list of running paths, process counts and memory.

## User service

`packaging/preload-ng@user.service`, installed by `cargo xtask install --user`
into `$XDG_CONFIG_HOME/systemd/user`, started with `systemctl --user`.

* It has no capabilities, so `fanotify_init` is refused: the daemon logs
  `fanotify init failed (need CAP_SYS_ADMIN)` and runs on the procfs scanner
  alone. Coverage is narrower. That is expected, not a failure.
* For the same reason a plugin's `user =` cannot take effect: switching users
  needs `CAP_SETUID`/`CAP_SETGID`. Leave it out; the plugin runs as you.
* `StateDirectory=` is not available to a user unit on systemd 249 (it appeared
  for user units in systemd 254). The state path is therefore the daemon's own
  resolution, `XDG_CACHE_HOME` then `HOME/.cache`, so the unit sets
  `Environment=XDG_CACHE_HOME=%h/.cache` explicitly and the database lands in
  `~/.cache/preload-ng/state.db`. Override with `state_path` in
  `~/.config/preload-ng/config.toml`.
* The socket is `$XDG_RUNTIME_DIR/preload-ng/status.sock` for a non-root
  process (`default_socket_path()`), and `RuntimeDirectory=preload-ng` creates
  exactly that directory in the user manager. No group is involved.
* Do not point a user service and the system service at the same state
  database: the daemon takes a single-instance lock per database and refuses the
  second instance, and a root-owned 0600 file is not readable by a user service.

## Verification commands

```sh
systemd-analyze verify /tmp/preload-ng.service     # parse and verify a copy
cargo xtask install --dry-run
cargo xtask install --dry-run --force
cargo xtask uninstall --dry-run
SQLX_OFFLINE=true cargo test --workspace
cargo test -p xtask
cargo clippy --workspace --all-targets --all-features
cargo fmt --all -- --check
```

`systemd-analyze verify` needs the unit to be readable and takes no root; put a
copy in `/tmp` when you do not want to touch `/etc/systemd/system`. It reports
warnings from *other* units on the machine as well; only the lines naming your
file matter.

## Manual procedure (no systemd)

`cargo build --release -p cli`, install `target/release/cli` as
`/usr/local/bin/preload-ng`, create `/etc/preload-ng/config.toml` from
`docs/config.example.toml` with `state_path` set to a path the running user can
write, then run `preload-ng`. Without systemd nothing sets the priority: the
daemon's own `nice(19)` covers the main thread only, so start it as
`nice -n 19 preload-ng`, and accept that the workers created later inherit that
value only because `nice` is inherited across `fork()`.

## What install never does

* `systemctl enable`, `systemctl start`, `systemctl disable` (uninstall's
  `disable --now` is the only systemctl call in the tool).
* Any `dpkg`/`pacman` operation.
* Write to `/usr/lib/systemd/system`.
* Delete the learned database, except by `--purge` with the typed word.
* Overwrite an existing config, except with `--force`.
