#![forbid(unsafe_code)]

mod marks;
mod mountinfo;
mod reader;
mod stats;

pub use stats::FanotifyStats;

use crate::domain::MapSegment;
use crate::observation::{ObservationEvent, ObservationSource};
use nix::sys::fanotify::{EventFFlags, Fanotify, InitFlags};
use reader::{EventBuffer, reader_loop};
use stats::FanotifyCounters;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{info, warn};

/// 初回のマウント列挙を待つ上限。
///
/// `try_new` がここで待つのは、列挙が終わる前にデーモンが最初の tick を回すと、
/// マークが張られていないファイルシステム上のイベントを丸ごと取りこぼすため。
/// 一方で procfs や FUSE の応答待ちで起動が止まるのは避けたいので上限を設ける。
const FIRST_ENUMERATE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct FanotifyWatcher {
    buffer: Arc<Mutex<EventBuffer>>,
    counters: Arc<FanotifyCounters>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    marker: Option<JoinHandle<()>>,
}

impl FanotifyWatcher {
    pub fn try_new() -> Option<Arc<Self>> {
        let fan = match Fanotify::init(
            // FAN_UNLIMITED_QUEUE がないと既定 16384 件でキューが溢れる。溢れた分は
            // 観測の穴になり、精度メトリクスの分母が欠ける。CAP_SYS_ADMIN が要るが、
            // fanotify 自体が同じ権限を要するので追加の要求にはならない。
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

        // マークは marker スレッドが一手に引き受ける。ここで `/` を直接マークすると、
        // marker 側の MarkState が知らないマークが 1 つ存在することになり、アンマウント
        // 追従の記録と実際のマーク集合がずれる。`/` を支える superblock は
        // `select_mark_targets` の第 3 規則が無条件に拾うので、取りこぼしはない。
        let fan = Arc::new(fan);
        let buffer = Arc::new(Mutex::new(EventBuffer::default()));
        let counters = Arc::new(FanotifyCounters::default());
        let stop = Arc::new(AtomicBool::new(false));

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<usize>(1);

        let marker = {
            let fan = Arc::clone(&fan);
            let stop = Arc::clone(&stop);
            let counters = Arc::clone(&counters);
            match std::thread::Builder::new()
                .name("fanotify-marker".into())
                .spawn(move || marks::marker_loop(fan, stop, counters, ready_tx))
            {
                Ok(h) => h,
                Err(err) => {
                    warn!(?err, "failed to spawn fanotify marker thread");
                    return None;
                }
            }
        };

        // 最初のマークが張られるまで待つ。タイムアウトしても marker スレッドは走り
        // 続けるので、遅れてマークが張られる分には問題ない。
        let marked = match ready_rx.recv_timeout(FIRST_ENUMERATE_TIMEOUT) {
            Ok(count) => count,
            Err(_) => {
                warn!(
                    timeout = ?FIRST_ENUMERATE_TIMEOUT,
                    "first fanotify mount enumeration did not finish in time; continuing"
                );
                0
            }
        };

        if marked == 0 {
            // マークが 1 つも張れていない状態では、リーダーを起動してもイベントは
            // 来ない。スレッドを 1 本無駄に持つより、fanotify 非対応として扱うほうが
            // 上位（`ProcfsScanner`）の分岐が素直になる。
            warn!("no filesystems could be marked for fanotify; disabling fanotify watcher");
            stop.store(true, Ordering::Relaxed);
            let _ = marker.join();
            return None;
        }

        let reader = {
            let fan = Arc::clone(&fan);
            let buffer = Arc::clone(&buffer);
            let counters = Arc::clone(&counters);
            let reader_stop = Arc::clone(&stop);
            match std::thread::Builder::new()
                .name("fanotify-reader".into())
                .spawn(move || reader_loop(fan, buffer, counters, reader_stop))
            {
                Ok(h) => h,
                Err(err) => {
                    warn!(?err, "failed to spawn fanotify reader thread");
                    stop.store(true, Ordering::Relaxed);
                    let _ = marker.join();
                    return None;
                }
            }
        };

        info!(marked_mounts = marked, "fanotify watcher started");
        Some(Arc::new(Self {
            buffer,
            counters,
            stop,
            reader: Some(reader),
            marker: Some(marker),
        }))
    }

    pub fn drain(&self, time: u64) -> Vec<ObservationEvent> {
        let buf = {
            let mut guard = match self.buffer.lock() {
                Ok(b) => b,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::take(&mut *guard)
        };

        let mut events = Vec::with_capacity(buf.exes.len() + buf.maps.len());

        for (path, pid) in buf.exes {
            events.push(ObservationEvent::ExeSeen { path, pid });
        }

        for ((exe_path, file_path), fm) in buf.maps {
            let mut segment = MapSegment::from_arc(file_path, 0, fm.size, time);
            segment.device = fm.device;
            segment.inode = fm.inode;
            events.push(ObservationEvent::MapSeen {
                exe_path,
                map: segment,
                source: ObservationSource::FileOpen,
            });
        }

        events
    }

    /// 現在のカウンタとバッファ長のスナップショット。
    pub fn stats(&self) -> FanotifyStats {
        use std::sync::atomic::Ordering::Relaxed;

        let (buffered_exes, buffered_maps) = self
            .buffer
            .lock()
            .map(|b| (b.exes.len(), b.maps.len()))
            .unwrap_or((0, 0));

        FanotifyStats {
            marked_mounts: self.counters.marked_mounts.load(Relaxed),
            queue_overflows: self.counters.queue_overflows.load(Relaxed),
            events_seen: self.counters.events_seen.load(Relaxed),
            events_dropped: self.counters.events_dropped.load(Relaxed),
            buffered_exes,
            buffered_maps,
        }
    }
}

impl std::fmt::Debug for FanotifyWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stats = self.stats();
        f.debug_struct("FanotifyWatcher")
            .field("marked_mounts", &stats.marked_mounts)
            .field("buffered_exes", &stats.buffered_exes)
            .field("buffered_maps", &stats.buffered_maps)
            .field("queue_overflows", &stats.queue_overflows)
            .field("active", &!self.stop.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for FanotifyWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.marker.take() {
            let _ = handle.join();
        }
    }
}
