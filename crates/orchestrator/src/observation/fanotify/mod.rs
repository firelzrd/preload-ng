#![forbid(unsafe_code)]

mod marks;
mod mountinfo;
mod reader;

use crate::domain::MapSegment;
use crate::observation::ObservationEvent;
use nix::sys::fanotify::{EventFFlags, Fanotify, InitFlags, MarkFlags, MaskFlags};
use reader::{EventBuffer, reader_loop};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use tracing::{info, warn};

pub struct FanotifyWatcher {
    buffer: Arc<Mutex<EventBuffer>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FanotifyWatcher {
    pub fn try_new() -> Option<Arc<Self>> {
        let fan = match Fanotify::init(
            InitFlags::FAN_CLOEXEC | InitFlags::FAN_CLASS_NOTIF | InitFlags::FAN_NONBLOCK,
            EventFFlags::O_RDONLY | EventFFlags::O_CLOEXEC | EventFFlags::O_LARGEFILE,
        ) {
            Ok(f) => f,
            Err(err) => {
                warn!(?err, "fanotify init failed (need CAP_SYS_ADMIN)");
                return None;
            }
        };

        let root = match std::fs::File::open("/") {
            Ok(f) => f,
            Err(err) => {
                warn!(?err, "failed to open / for fanotify mark");
                return None;
            }
        };

        if let Err(err) = fan.mark(
            MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
            MaskFlags::FAN_OPEN,
            &root,
            None::<&std::path::Path>,
        ) {
            warn!(?err, "fanotify mark failed");
            return None;
        }

        let buffer = Arc::new(Mutex::new(EventBuffer::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let handle = {
            let buffer = Arc::clone(&buffer);
            let stop = Arc::clone(&stop);
            match std::thread::Builder::new()
                .name("fanotify-reader".into())
                .spawn(move || reader_loop(fan, buffer, stop))
            {
                Ok(h) => h,
                Err(err) => {
                    warn!(?err, "failed to spawn fanotify reader thread");
                    return None;
                }
            }
        };

        info!("fanotify watcher started");
        Some(Arc::new(Self {
            buffer,
            stop,
            handle: Some(handle),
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
            });
        }

        events
    }
}

impl std::fmt::Debug for FanotifyWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (exes, maps) = self
            .buffer
            .lock()
            .map(|b| (b.exes.len(), b.maps.len()))
            .unwrap_or((0, 0));
        f.debug_struct("FanotifyWatcher")
            .field("buffered_exes", &exes)
            .field("buffered_maps", &maps)
            .field("active", &!self.stop.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for FanotifyWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
