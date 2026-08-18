#![forbid(unsafe_code)]

use nix::sys::fanotify::Fanotify;
use rustc_hash::FxHashMap;
use std::os::fd::AsRawFd;
use std::os::linux::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

pub(super) fn reader_loop(fan: Fanotify, buffer: Arc<Mutex<EventBuffer>>, stop: Arc<AtomicBool>) {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::fmt::Write as FmtWrite;

    let self_pid = std::process::id() as i32;
    use std::os::fd::AsFd;
    let mut poll_fds = [PollFd::new(fan.as_fd(), PollFlags::POLLIN)];
    // Reusable string to avoid per-event heap allocations for proc paths.
    let mut proc_path = String::with_capacity(48);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let events = match fan.read_events() {
            Ok(events) => events,
            Err(nix::errno::Errno::EAGAIN) => {
                // Wait for readability instead of busy-sleeping.
                let _ = poll(&mut poll_fds, PollTimeout::from(100u16));
                continue;
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(err) => {
                warn!(?err, "fanotify read_events failed");
                break;
            }
        };

        for event in &events {
            let Some(fd) = event.fd() else {
                continue; // queue overflow
            };

            let pid = event.pid();
            if pid == self_pid || pid <= 0 {
                continue;
            }

            let raw_fd = fd.as_raw_fd();

            // Resolve file path from fd (reuse buffer to avoid alloc).
            proc_path.clear();
            let _ = write!(proc_path, "/proc/self/fd/{raw_fd}");
            let file_path = match std::fs::read_link(&proc_path) {
                Ok(p) => p,
                Err(_) => continue,
            };

            // Skip virtual/temp filesystems.
            let path_str = match file_path.to_str() {
                Some(s) => s,
                None => continue,
            };
            if SKIP_PREFIXES
                .iter()
                .any(|prefix| path_str.starts_with(prefix))
            {
                continue;
            }

            // Only regular files with nonzero size.
            let meta = match std::fs::metadata(&file_path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if !meta.is_file() || meta.len() == 0 {
                continue;
            }
            let file_meta = FileMeta {
                size: meta.len(),
                device: meta.st_dev(),
                inode: meta.st_ino(),
            };

            // Resolve exe path of the opening process (reuse buffer).
            proc_path.clear();
            let _ = write!(proc_path, "/proc/{pid}/exe");
            let exe_path = match std::fs::read_link(&proc_path) {
                Ok(p) => p,
                Err(_) => continue,
            };

            let file_path: Arc<Path> = Arc::from(file_path.as_path());
            let exe_path: Arc<Path> = Arc::from(exe_path.as_path());

            let mut buf = match buffer.lock() {
                Ok(b) => b,
                Err(poisoned) => poisoned.into_inner(),
            };
            buf.exes.entry(exe_path.clone()).or_insert(pid as u32);
            buf.maps.entry((exe_path, file_path)).or_insert(file_meta);
        }
    }

    trace!("fanotify reader loop exited");
}
