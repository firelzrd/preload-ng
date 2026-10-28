#![deny(unsafe_code)]

//! Executes the plan.
//!
//! Concurrency control, narrowing with `mincore` and building the report are
//! gathered here, leaving each backend only the syscall itself
//! ([`FetchStrategy`]). There used to be two executors that differed only in
//! "whether the closure does its own mincore", and task spawning, concurrency
//! control and aggregation were written twice.
//!
//! The plan is read in segments, each one share of the budget as it stands when the segment
//! is cut ([`CHECK_FRACTION`]). Between segments the plan's score order holds; within one,
//! maps are read in the order `sortstrategy` asks for (on a rotating disk, `block` means
//! physical position), since all of a segment is read before memory is looked at again.

use crate::domain::{MapId, MapKey};
use crate::prefetch::layout;
use crate::prefetch::strategy::FetchStrategy;
use crate::prefetch::{PrefetchPlan, PrefetchReport, Prefetcher};
use crate::stores::Stores;
use async_trait::async_trait;
use config::SortStrategy;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tracing::{debug, info};

/// Fraction of the remaining budget that may be read before it is checked again: 1/16. It is
/// also the size of a segment, the unit the maps are put in reading order within.
///
/// Checking the budget before every map would cost more than many of the reads it guards,
/// so the prefetcher reads on until it has used this share of what the last check found, and
/// only then looks again (Achilles and the tortoise: each step covers a fixed share of the
/// distance left). The share is small because a read from slow storage takes time, and a
/// program that allocates quickly can fill memory meanwhile; a half would let one step
/// prefetch into memory that is already needed. With 1/16 the checks number about
/// `16 ln(budget / read size)`, a few hundred to drain 15 GiB in 4 KiB reads, however many
/// maps the plan holds.
const CHECK_FRACTION: i64 = 16;

/// Reports the budget as it stands now, in bytes; `None` if it cannot be read.
pub type BudgetSource = Arc<dyn Fn() -> Option<i64> + Send + Sync>;

pub struct ConcurrentPrefetcher<S: FetchStrategy> {
    strategy: Arc<S>,
    concurrency: usize,
    /// Overrides how the budget is read while prefetching (tests).
    budget_source: Option<BudgetSource>,
}

impl<S: FetchStrategy> ConcurrentPrefetcher<S> {
    pub fn new(strategy: S, concurrency: usize) -> Self {
        Self {
            strategy: Arc::new(strategy),
            concurrency: concurrency.max(1),
            budget_source: None,
        }
    }

    /// Reads the budget from `source` instead of from memory statistics, for plans that carry
    /// a memory policy.
    pub fn with_budget_source(mut self, source: BudgetSource) -> Self {
        self.budget_source = Some(source);
        self
    }
}

impl<S: FetchStrategy + std::fmt::Debug> std::fmt::Debug for ConcurrentPrefetcher<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConcurrentPrefetcher")
            .field("strategy", &self.strategy)
            .field("concurrency", &self.concurrency)
            .finish()
    }
}

/// One map of the plan. The plan is in score order and so is this list.
struct Item {
    map_id: MapId,
    key: MapKey,
    path: Arc<Path>,
    offset: i64,
    length: i64,
}

fn plan_items(plan: &PrefetchPlan, stores: &Stores) -> Vec<Item> {
    plan.maps
        .iter()
        .filter_map(|map_id| {
            let map = stores.maps.get(*map_id)?;
            Some(Item {
                map_id: *map_id,
                key: map.key(),
                path: map.path.clone(),
                offset: map.offset as i64,
                length: map.length as i64,
            })
        })
        .collect()
}

/// Where a map is read within its segment; segments are read in ascending order of this.
///
/// Only maps of one segment are ever compared, so whatever order this gives, a map can only
/// overtake maps of its own segment, all of which are read before the budget is looked at
/// again. The variants never meet in one segment except under `block`, where a map whose
/// physical position is unknown falls back to its inode and follows the ones that have one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    /// Device and physical byte offset (`block` on a rotating disk, or one that cannot say).
    Disk(u64, u64),
    /// Device, inode and offset (`inode`, or `block` without a physical position). On ext4
    /// inode numbers follow the block groups, so this approximates disk order.
    Inode(u64, u64, i64),
    /// Path and offset (`path`).
    Path(Arc<Path>, i64),
    /// Position in the plan (`none`, and `block` on a disk without seek cost).
    Plan(usize),
}

/// Where `item`, at position `at` of the plan, is read in its segment under `sort`.
fn place(sort: SortStrategy, file: &File, item: &Item, at: usize) -> Place {
    match sort {
        SortStrategy::None => Place::Plan(at),
        SortStrategy::Path => Place::Path(item.path.clone(), item.offset),
        SortStrategy::Inode => match file.metadata() {
            Ok(meta) => Place::Inode(meta.dev(), meta.ino(), item.offset),
            Err(_) => Place::Plan(at),
        },
        SortStrategy::Block => {
            let Ok(meta) = file.metadata() else {
                return Place::Plan(at);
            };
            // No seek cost, nothing to gain: skip the lookup and keep the score order.
            if layout::rotational(meta.dev()) == Some(false) {
                return Place::Plan(at);
            }
            match layout::physical_offset(file, &meta, item.offset) {
                Some(physical) => Place::Disk(meta.dev(), physical),
                None => Place::Inode(meta.dev(), meta.ino(), item.offset),
            }
        }
    }
}

/// What reading a map would take, found before it is given a place in a segment.
enum Probe {
    /// Zero length: counted as processed, nothing to read.
    Empty,
    /// The file could not be opened.
    Failed(std::io::Error),
    /// Every page is cached already. Carries the planned bytes.
    Resident(u64),
    /// Part or all of it must be read.
    Uncached {
        planned: u64,
        uncached: u64,
        place: Place,
    },
}

/// Opens `item`'s file (reusing `last` when it is the same file, as consecutive maps often
/// are), asks the page cache how much of the map is missing, and places the map.
fn probe(
    item: &Item,
    at: usize,
    sort: SortStrategy,
    last: &mut Option<(Arc<Path>, File)>,
) -> Probe {
    let planned = item.length.max(0) as u64;
    if planned == 0 {
        return Probe::Empty;
    }
    let file = match last {
        Some((path, file)) if *path == item.path => file,
        _ => match open_for_prefetch(&item.path) {
            Ok(file) => &last.insert((item.path.clone(), file)).1,
            Err(err) => return Probe::Failed(err),
        },
    };
    // `cachestat` answers in one call, where `mincore` needs an mmap and an munmap around it.
    let uncached = match cached_bytes(file, item.offset, item.length) {
        Some(cached) if cached >= planned => return Probe::Resident(planned),
        Some(cached) => planned - cached,
        None => planned,
    };
    Probe::Uncached {
        planned,
        uncached,
        place: place(sort, file, item, at),
    }
}

/// What the budget allows for the next segment.
enum Room {
    /// No memory statistics to go by: the plan's own budget already bounded it.
    Unlimited,
    /// Memory has run short: nothing more is read.
    Gone,
    /// Bytes that may still be read in all.
    Bytes(i64),
}

/// The budget as it stands, looked at once per segment.
struct Budget {
    source: Option<BudgetSource>,
    /// The plan's budget, computed moments ago, stands in for the first look.
    first: Option<i64>,
    checks: u32,
}

impl Budget {
    fn new(source: Option<BudgetSource>, planned: i64) -> Self {
        Self {
            source,
            first: Some(planned),
            checks: 0,
        }
    }

    fn room(&mut self) -> Room {
        let Some(source) = &self.source else {
            return Room::Unlimited;
        };
        let budget = match self.first.take() {
            Some(budget) => Some(budget),
            None => {
                self.checks += 1;
                source()
            }
        };
        match budget {
            None => Room::Unlimited,
            Some(budget) if budget <= 0 => Room::Gone,
            Some(budget) => Room::Bytes(budget),
        }
    }
}

/// A map given a place in the current segment.
struct Ready {
    at: usize,
    planned: u64,
}

/// The plan cut into segments as it is read. Shared by the workers behind a lock: whoever
/// finds the current segment empty cuts the next one.
struct Schedule {
    items: Vec<Item>,
    sort: SortStrategy,
    /// The most a segment may hold, in bytes, whatever the budget (`prefetch_segment_mib`).
    ///
    /// A share is proportional to the budget, so right after boot, with 25 GiB free, one share
    /// would be 1.5 GiB: about the 5% of RAM kept free, and 30 seconds of reading on a disk
    /// that moves 50 MiB/s, during which memory is not looked at once. The default 256 MiB
    /// bounds that to about 5 seconds on such a disk and 0.2 seconds on NVMe. It only binds
    /// while the budget is above 16 times the cap, and adds about one check per cap's worth
    /// read there, some tens of microseconds in all.
    cap: i64,
    /// The first map of the plan not yet placed in a segment.
    cursor: usize,
    /// The current segment, in reading order.
    ready: std::collections::VecDeque<Ready>,
    budget: Budget,
    /// Outcomes decided while cutting: resident, unopenable and not reached maps.
    report: WorkerReport,
}

impl Schedule {
    fn finished(&self) -> bool {
        self.cursor >= self.items.len() && self.ready.is_empty()
    }

    /// Cuts the next segment: looks at the budget once, takes maps in score order until their
    /// uncached bytes fill [`CHECK_FRACTION`] of it (at most [`Schedule::cap`]), and puts
    /// them in reading order.
    ///
    /// The segment is cut now, not when the plan was made, because the distance left changes
    /// while the plan is read: another program may take memory between two segments, and the
    /// next one then shrinks with it.
    fn cut(&mut self, mut probe: impl FnMut(&Item, usize) -> Probe) {
        let (budget, share) = match self.budget.room() {
            Room::Unlimited => (i64::MAX, i64::MAX),
            Room::Gone => {
                for item in &self.items[self.cursor..] {
                    self.report.report.not_reached.push(item.map_id);
                }
                self.cursor = self.items.len();
                return;
            }
            Room::Bytes(budget) => (budget, (budget / CHECK_FRACTION).clamp(1, self.cap)),
        };
        let mut segment: Vec<(Place, Ready)> = Vec::new();
        let mut filled = 0i64;
        while let Some(item) = self.items.get(self.cursor) {
            let at = self.cursor;
            match probe(item, at) {
                Probe::Empty => self.report.report.num_maps += 1,
                Probe::Failed(err) => {
                    debug!(key = ?item.key, %err, "prefetch failed");
                    self.report.report.failures.push(item.key.clone());
                }
                Probe::Resident(planned) => self.report.read(item.map_id, &item.path, planned, 0),
                Probe::Uncached {
                    planned,
                    uncached,
                    place,
                } => {
                    let bytes = uncached as i64;
                    // Larger than all that is left: it can never fit, smaller ones still may.
                    if bytes > budget {
                        self.report.report.not_reached.push(item.map_id);
                        self.cursor += 1;
                        continue;
                    }
                    // Does not fit what is left of this share: it opens the next segment,
                    // after the budget has been looked at again.
                    if !segment.is_empty() && filled.saturating_add(bytes) > share {
                        break;
                    }
                    segment.push((place, Ready { at, planned }));
                    filled = filled.saturating_add(bytes);
                    if filled >= share {
                        self.cursor += 1;
                        break;
                    }
                }
            }
            self.cursor += 1;
        }
        // Stable, so equal places keep the score order.
        segment.sort_by(|a, b| a.0.cmp(&b.0));
        self.ready
            .extend(segment.into_iter().map(|(_, ready)| ready));
    }
}

/// What one worker did.
#[derive(Default)]
struct WorkerReport {
    report: PrefetchReport,
}

impl WorkerReport {
    fn read(&mut self, map_id: MapId, path: &Arc<Path>, planned: u64, fetched: u64) {
        let report = &mut self.report;
        report.num_maps += 1;
        report.fetched_bytes = report.fetched_bytes.saturating_add(fetched);
        report.skipped_cached_bytes = report
            .skipped_cached_bytes
            .saturating_add(planned.saturating_sub(fetched));
        // Actual reads are also recorded per path. Different segments of the same file can be
        // in the plan, so they are summed.
        if fetched > 0 {
            let slot = report.fetched_per_path.entry(path.clone()).or_insert(0u64);
            *slot = slot.saturating_add(fetched);
        }
        // Not a single byte fetched = all pages resident. Do not check it again on the next
        // tick.
        if fetched == 0 && planned > 0 {
            report.fully_resident.push(map_id);
        }
    }
}

/// The plan's segment cap in the schedule's terms: 0 is no cap.
fn segment_cap(planned: u64) -> i64 {
    match planned {
        0 => i64::MAX,
        cap => i64::try_from(cap).unwrap_or(i64::MAX),
    }
}

/// Reads maps off the schedule until it is finished, cutting the next segment whenever the
/// current one runs out.
fn work<S: FetchStrategy + ?Sized>(strategy: &S, schedule: &Mutex<Schedule>) -> PrefetchReport {
    let mut out = WorkerReport::default();
    let mut last: Option<(Arc<Path>, File)> = None;
    loop {
        let next = {
            let mut schedule = schedule
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(ready) = schedule.ready.pop_front() {
                    let item = &schedule.items[ready.at];
                    break Some((
                        ready,
                        item.map_id,
                        item.key.clone(),
                        item.path.clone(),
                        item.offset,
                        item.length,
                    ));
                }
                if schedule.finished() {
                    break None;
                }
                let sort = schedule.sort;
                let mut probe_last = None;
                schedule.cut(|item, at| probe(item, at, sort, &mut probe_last));
            }
        };
        let Some((ready, map_id, key, path, offset, length)) = next else {
            break;
        };
        let file = match &last {
            Some((open, file)) if *open == path => file,
            _ => match open_for_prefetch(&path) {
                Ok(file) => &last.insert((path.clone(), file)).1,
                Err(err) => {
                    debug!(?key, %err, "prefetch failed");
                    out.report.failures.push(key);
                    continue;
                }
            },
        };
        match fetch_range(strategy, file, offset, length) {
            Ok(fetched) => out.read(map_id, &path, ready.planned, fetched),
            Err(err) => {
                debug!(?key, %err, "prefetch failed");
                out.report.failures.push(key);
            }
        }
    }
    out.report
}

fn merge(into: &mut PrefetchReport, part: PrefetchReport) {
    into.num_maps += part.num_maps;
    into.fetched_bytes = into.fetched_bytes.saturating_add(part.fetched_bytes);
    into.skipped_cached_bytes = into
        .skipped_cached_bytes
        .saturating_add(part.skipped_cached_bytes);
    into.fully_resident.extend(part.fully_resident);
    into.failures.extend(part.failures);
    into.not_reached.extend(part.not_reached);
    for (path, bytes) in part.fetched_per_path {
        let slot = into.fetched_per_path.entry(path).or_insert(0u64);
        *slot = slot.saturating_add(bytes);
    }
}

#[async_trait]
impl<S: FetchStrategy> Prefetcher for ConcurrentPrefetcher<S> {
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport {
        let items = plan_items(plan, stores);
        let source: Option<BudgetSource> = match (plan.memory_policy, &self.budget_source) {
            (None, _) => None,
            (Some(_), Some(source)) => Some(source.clone()),
            (Some(policy), None) => {
                let policy = policy.clamp();
                Some(Arc::new(move || {
                    let mem = crate::observation::CompositeScanner::read_memstat().ok()?;
                    Some((crate::prefetch::planner::budget_kb(policy, &mem) * 1024) as i64)
                }))
            }
        };
        let workers = self.concurrency.min(items.len());
        let schedule = Arc::new(Mutex::new(Schedule {
            items,
            sort: plan.sort,
            cap: segment_cap(plan.segment_cap),
            cursor: 0,
            ready: std::collections::VecDeque::new(),
            budget: Budget::new(source, plan.budget_bytes as i64),
            report: WorkerReport::default(),
        }));

        // One blocking task per worker for the whole plan, not one per map: handing each map
        // to the thread pool cost more than checking a resident one.
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let (strategy, schedule) = (Arc::clone(&self.strategy), Arc::clone(&schedule));
                tokio::task::spawn_blocking(move || work(strategy.as_ref(), &schedule))
            })
            .collect();

        let mut report = PrefetchReport::default();
        for handle in handles {
            match handle.await {
                Ok(part) => merge(&mut report, part),
                Err(err) => debug!(%err, "prefetch worker failed"),
            }
        }
        let mut schedule = schedule
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        merge(&mut report, std::mem::take(&mut schedule.report.report));
        report.total_bytes = plan.total_bytes;
        report.memory_checks = schedule.budget.checks;
        report
    }

    fn name(&self) -> &'static str {
        self.strategy.name()
    }
}

/// Whether `O_NOATIME` has been given up on.
///
/// `open(2)` refuses `O_NOATIME` with **EPERM** when the real UID does not
/// match the file owner and the process lacks `CAP_FOWNER`. This is **a
/// property of the process**, not of each file, so once refused it is not
/// requested again. Throwing away the first open every time is pure waste.
static NOATIME_REFUSED: AtomicBool = AtomicBool::new(false);

/// Opens a file for prefetching.
///
/// `O_NOATIME` avoids atime updates, which matters for a daemon that warms
/// thousands of files. But **it cannot be used on files the process does not
/// own**.
///
/// It used to be set unconditionally, so running as non-root could not open
/// a single system library (`/usr/lib/.../libc.so.6` and `/etc/ld.so.cache`
/// are both owned by root). Plans were made but every execution failed, and
/// the failures only went to `debug!`, so nothing more could be learned than
/// "somehow nothing gets faster".
fn open_for_prefetch(path: &Path) -> std::io::Result<File> {
    if !NOATIME_REFUSED.load(Ordering::Relaxed) {
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOATIME)
            .open(path)
        {
            Ok(file) => return Ok(file),
            Err(err) if err.raw_os_error() == Some(libc::EPERM) => {
                // Report only once. Reporting per file would produce thousands of lines.
                if !NOATIME_REFUSED.swap(true, Ordering::Relaxed) {
                    info!(
                        "O_NOATIME refused: not the file owner and no CAP_FOWNER. \
                         Prefetching without it; reads will update atime."
                    );
                }
            }
            Err(err) => return Err(err),
        }
    }

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
}

/// Fetches one map's range from an open file: only the uncached parts if the strategy wants
/// them narrowed, else the whole range (the strategy checks residency itself).
fn fetch_range<S: FetchStrategy + ?Sized>(
    strategy: &S,
    file: &File,
    offset: i64,
    length: i64,
) -> std::io::Result<u64> {
    if !strategy.wants_uncached_ranges() {
        return strategy.fetch(file, offset, length);
    }
    let mut fetched = 0u64;
    for (range_offset, range_length) in uncached_ranges(file, offset, length) {
        fetched = fetched.saturating_add(strategy.fetch(file, range_offset, range_length)?);
    }
    Ok(fetched)
}

/// `cachestat(2)`: Linux 6.5, the same number on every architecture. The `libc` crate does not
/// define it for x86_64 yet.
const SYS_CACHESTAT: libc::c_long = 451;

/// Whether `cachestat(2)` may be called: not yet known, usable, or not.
static CACHESTAT: AtomicU8 = AtomicU8::new(CACHESTAT_UNKNOWN);
const CACHESTAT_UNKNOWN: u8 = 0;
const CACHESTAT_USABLE: u8 = 1;
const CACHESTAT_UNUSABLE: u8 = 2;

/// Decides, once, whether `cachestat(2)` can be used, before anything calls it.
///
/// **Calling it blind can kill the daemon.** Under a seccomp allow-list (the shipped unit has
/// one) a system call the list does not name is not refused but answered with SIGSYS for the
/// whole process, and systemd releases older than `cachestat` (249, say) cannot name it at
/// all: 0.4.0-beta3 died this way on its first prefetch, five times in a row. So without a
/// filter it is tried here directly, and under one `probe` decides: it should run the call in
/// a child process, which inherits the filter, and say whether the child survived.
pub fn decide_cachestat(probe: impl FnOnce() -> bool) {
    let usable = if seccomp_filtered() {
        probe()
    } else {
        cachestat_works()
    };
    let state = if usable {
        CACHESTAT_USABLE
    } else {
        CACHESTAT_UNUSABLE
    };
    CACHESTAT.store(state, Ordering::Relaxed);
    info!(usable, "cachestat(2) for residency checks");
}

/// For the probe child: call `cachestat(2)` once and return the process exit code, 0 if it
/// worked. Under a filter that does not allow it the process dies of SIGSYS instead.
pub fn cachestat_probe_exit_code() -> i32 {
    if cachestat_works() { 0 } else { 1 }
}

/// Whether a seccomp filter is installed on this process (`Seccomp: 2` in
/// `/proc/self/status`). Unreadable counts as filtered: the safe answer.
fn seccomp_filtered() -> bool {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return true;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("Seccomp:"))
        .is_none_or(|mode| mode.trim() != "0")
}

/// Calls `cachestat(2)` on this program's own file. Only safe where no filter can forbid it.
fn cachestat_works() -> bool {
    std::env::current_exe()
        .and_then(File::open)
        .is_ok_and(|file| raw_cachestat(&file, 0, 4096).is_some())
}

#[repr(C)]
struct CachestatRange {
    off: u64,
    len: u64,
}

#[repr(C)]
#[derive(Default)]
struct Cachestat {
    nr_cache: u64,
    nr_dirty: u64,
    nr_writeback: u64,
    nr_evicted: u64,
    nr_recently_evicted: u64,
}

/// Bytes of `[offset, offset + length)` in the page cache, counted in whole pages and capped
/// at `length`; `None` if the kernel cannot say.
fn cached_bytes(file: &File, offset: i64, length: i64) -> Option<u64> {
    if CACHESTAT.load(Ordering::Relaxed) == CACHESTAT_UNKNOWN {
        // Nobody decided (tests, tools): decide without a child, which is safe because a
        // filtered process then simply does not use it.
        decide_cachestat(|| false);
    }
    if CACHESTAT.load(Ordering::Relaxed) != CACHESTAT_USABLE || offset < 0 || length <= 0 {
        return None;
    }
    raw_cachestat(file, offset, length)
}

/// The system call itself. See [`decide_cachestat`] before calling it anywhere new.
fn raw_cachestat(file: &File, offset: i64, length: i64) -> Option<u64> {
    use std::os::fd::AsRawFd;
    let range = CachestatRange {
        off: offset as u64,
        len: length as u64,
    };
    let mut stat = Cachestat::default();
    // SAFETY: both pointers are to live, correctly laid out structs for the duration of the
    // call, and the kernel writes only `stat`.
    #[allow(unsafe_code)]
    let ret = unsafe {
        libc::syscall(
            SYS_CACHESTAT,
            file.as_raw_fd(),
            &range as *const CachestatRange,
            &mut stat as *mut Cachestat,
            0u32,
        )
    };
    if ret != 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS) {
            CACHESTAT.store(CACHESTAT_UNUSABLE, Ordering::Relaxed);
        }
        return None;
    }
    #[allow(unsafe_code)]
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    Some(stat.nr_cache.saturating_mul(page).min(length as u64))
}

/// Queries the page cache with `mincore(2)` and returns the contiguous uncached ranges.
///
/// If `mincore` is unavailable, returns the whole range (if it cannot be narrowed, fetch it all).
pub(super) fn uncached_ranges(file: &File, offset: i64, length: i64) -> Vec<(i64, i64)> {
    use nix::sys::mman;
    use std::num::NonZeroUsize;

    if length <= 0 {
        return vec![];
    }

    #[allow(unsafe_code)]
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    if page_size == 0 {
        return vec![(offset, length)];
    }

    // Align offset down and length up to page boundaries for mmap.
    let aligned_offset = (offset as usize) & !(page_size - 1);
    let end = (offset as usize) + (length as usize);
    let aligned_end = (end + page_size - 1) & !(page_size - 1);
    let aligned_length = aligned_end - aligned_offset;

    let Some(map_len) = NonZeroUsize::new(aligned_length) else {
        return vec![];
    };

    #[allow(unsafe_code)]
    let addr = match unsafe {
        mman::mmap(
            None,
            map_len,
            mman::ProtFlags::PROT_READ,
            mman::MapFlags::MAP_PRIVATE,
            file,
            aligned_offset as i64,
        )
    } {
        Ok(a) => a,
        Err(_) => return vec![(offset, length)],
    };

    let num_pages = aligned_length / page_size;
    let mut vec = vec![0u8; num_pages];

    #[allow(unsafe_code)]
    let mincore_ok = unsafe { libc::mincore(addr.as_ptr(), aligned_length, vec.as_mut_ptr()) == 0 };

    #[allow(unsafe_code)]
    unsafe {
        let _ = mman::munmap(addr, aligned_length);
    }

    if !mincore_ok {
        return vec![(offset, length)];
    }

    // Convert the page-level cache bitmap into byte ranges of uncached regions.
    // Only consider pages that overlap the original [offset, offset+length) range.
    let orig_start = offset as usize;
    let orig_end = end;
    let mut ranges = Vec::new();
    let mut run_start: Option<usize> = None;

    for (i, &cached) in vec.iter().enumerate() {
        let page_start = aligned_offset + i * page_size;
        let page_end = page_start + page_size;

        // Skip pages entirely outside the original range.
        if page_end <= orig_start || page_start >= orig_end {
            if let Some(start) = run_start.take() {
                push_clamped(&mut ranges, start, page_start, orig_start, orig_end);
            }
            continue;
        }

        if (cached & 1) == 0 {
            run_start.get_or_insert(page_start);
        } else if let Some(start) = run_start.take() {
            push_clamped(&mut ranges, start, page_start, orig_start, orig_end);
        }
    }

    if let Some(start) = run_start {
        push_clamped(&mut ranges, start, orig_end, orig_start, orig_end);
    }

    ranges
}

fn push_clamped(
    ranges: &mut Vec<(i64, i64)>,
    start: usize,
    end: usize,
    orig_start: usize,
    orig_end: usize,
) {
    let clamped_start = start.max(orig_start) as i64;
    let clamped_end = end.min(orig_end) as i64;
    if clamped_end > clamped_start {
        ranges.push((clamped_start, clamped_end - clamped_start));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file the process does not own can still be opened for prefetching.
    ///
    /// Regression test. `O_NOATIME` used to be set unconditionally, so as
    /// non-root `open(2)` returned EPERM and not a single system library could
    /// be opened. `/usr/lib/.../libc.so.6` and `/etc/ld.so.cache` are both
    /// owned by root, so practically every prefetch was failing.
    ///
    /// When run as root, `CAP_FOWNER` makes the first attempt succeed and the
    /// fallback path is not taken. In either case the requirement is "can
    /// open", so the assertion holds as is.
    #[test]
    fn a_file_we_do_not_own_can_still_be_opened() {
        use std::os::unix::fs::MetadataExt;

        let candidates = [
            "/etc/passwd",
            "/usr/lib/x86_64-linux-gnu/libc.so.6",
            "/etc/hosts",
        ];
        let me = nix_uid();
        let Some(path) = candidates
            .iter()
            .map(Path::new)
            .find(|p| p.metadata().map(|m| m.uid() != me).unwrap_or(false))
        else {
            eprintln!("skipping: no readable file owned by another user was found");
            return;
        };

        let file = open_for_prefetch(path);
        assert!(
            file.is_ok(),
            "cannot open {}: {:?}. If files the process does not own cannot be \
             warmed, prefetch does not work",
            path.display(),
            file.err()
        );
    }

    /// Files the process owns can of course be opened. Checks that the
    /// fallback did not break everything.
    #[test]
    fn a_file_we_own_can_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mine");
        std::fs::write(&path, b"hello").unwrap();
        assert!(open_for_prefetch(&path).is_ok());
    }

    fn nix_uid() -> u32 {
        // `std` has no getuid, so take it from the owner of a file we created.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe");
        std::fs::write(&path, b"").unwrap();
        use std::os::unix::fs::MetadataExt;
        path.metadata().unwrap().uid()
    }
    use crate::domain::MapSegment;
    use crate::prefetch::strategy::{MadviseStrategy, ReadStrategy, ReadaheadStrategy};
    use std::io::Write;
    use std::sync::Mutex;

    fn temp_file(bytes: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(&vec![0x5au8; bytes]).unwrap();
        file.sync_all().unwrap();
        (dir, path)
    }

    fn plan_for(paths: &[(&std::path::Path, u64)]) -> (Stores, PrefetchPlan) {
        let mut stores = Stores::default();
        let mut maps = Vec::new();
        let mut total = 0u64;
        for (path, len) in paths {
            maps.push(stores.ensure_map(MapSegment::new(*path, 0, *len, 0)));
            total += len;
        }
        (
            stores,
            PrefetchPlan {
                maps,
                total_bytes: total,
                budget_bytes: total,
                skipped_resident: Vec::new(),
                memory_policy: None,
                sort: Default::default(),
                segment_cap: 0,
            },
        )
    }

    /// A strategy that records calls. Looks only at the executor's behavior.
    #[derive(Debug)]
    struct RecordingStrategy {
        calls: Mutex<Vec<(i64, i64)>>,
        wants_ranges: bool,
        /// Bytes `fetch` returns. With `None`, returns the requested length as is.
        fixed: Option<u64>,
    }

    impl RecordingStrategy {
        fn new(wants_ranges: bool) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                wants_ranges,
                fixed: None,
            }
        }
    }

    impl FetchStrategy for RecordingStrategy {
        fn fetch(&self, _file: &File, offset: i64, length: i64) -> std::io::Result<u64> {
            self.calls.lock().unwrap().push((offset, length));
            Ok(self.fixed.unwrap_or(length.max(0) as u64))
        }
        fn name(&self) -> &'static str {
            "recording"
        }
        fn wants_uncached_ranges(&self) -> bool {
            self.wants_ranges
        }
    }

    #[tokio::test]
    async fn a_missing_file_is_reported_as_a_failure() {
        let (stores, plan) = plan_for(&[(std::path::Path::new("/nonexistent/xtask-test"), 4096)]);
        let prefetcher = ConcurrentPrefetcher::new(ReadStrategy, 1);

        let report = prefetcher.execute(&plan, &stores).await;
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.num_maps, 0);
    }

    #[tokio::test]
    async fn a_zero_length_map_is_not_counted_as_resident() {
        // Treating length 0 as "all loaded" would put it in the residency
        // memory and it would never be checked again.
        let (_dir, path) = temp_file(4096);
        let (stores, plan) = plan_for(&[(path.as_path(), 0)]);
        let prefetcher = ConcurrentPrefetcher::new(ReadStrategy, 1);

        let report = prefetcher.execute(&plan, &stores).await;
        assert_eq!(report.num_maps, 1);
        assert!(report.fully_resident.is_empty());
    }

    #[tokio::test]
    async fn a_fully_resident_file_is_recorded_and_costs_no_fetch() {
        // Just written, so it is in the page cache.
        let (_dir, path) = temp_file(256 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 256 * 1024)]);
        let prefetcher = ConcurrentPrefetcher::new(ReadaheadStrategy, 1);

        let report = prefetcher.execute(&plan, &stores).await;
        assert_eq!(report.num_maps, 1);
        assert_eq!(report.fetched_bytes, 0, "nothing to fetch");
        assert_eq!(report.skipped_cached_bytes, 256 * 1024);
        assert_eq!(report.fully_resident.len(), 1);
    }

    #[tokio::test]
    async fn both_range_modes_produce_the_same_report_shape() {
        // Whether a strategy does its own residency check must not be visible outside the executor.
        let (_dir, path) = temp_file(128 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 128 * 1024)]);

        let with_ranges = ConcurrentPrefetcher::new(RecordingStrategy::new(true), 1)
            .execute(&plan, &stores)
            .await;
        let without = ConcurrentPrefetcher::new(RecordingStrategy::new(false), 1)
            .execute(&plan, &stores)
            .await;

        assert_eq!(with_ranges.num_maps, without.num_maps);
        assert_eq!(with_ranges.total_bytes, without.total_bytes);
        assert_eq!(with_ranges.failures.len(), without.failures.len());
    }

    #[tokio::test]
    async fn a_strategy_that_wants_ranges_is_called_per_uncached_range() {
        // The file is resident, so there are 0 uncached ranges -> never called.
        let (_dir, path) = temp_file(64 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 64 * 1024)]);

        let strategy = RecordingStrategy::new(true);
        let prefetcher = ConcurrentPrefetcher::new(strategy, 1);
        let report = prefetcher.execute(&plan, &stores).await;

        assert_eq!(report.fetched_bytes, 0);
        assert_eq!(
            prefetcher.strategy.calls.lock().unwrap().len(),
            0,
            "no syscall at all when already resident"
        );
    }

    #[tokio::test]
    async fn a_strategy_that_handles_its_own_ranges_gets_the_whole_span() {
        // A freshly written file is fully resident and would be skipped before any strategy
        // runs. The map reaches past the end of the file, so part of it is never cached.
        let (_dir, path) = temp_file(64 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 128 * 1024)]);

        let prefetcher = ConcurrentPrefetcher::new(RecordingStrategy::new(false), 1);
        let _ = prefetcher.execute(&plan, &stores).await;

        let calls = prefetcher.strategy.calls.lock().unwrap().clone();
        assert_eq!(calls, vec![(0, 128 * 1024)], "once for the whole range");
    }

    /// A resident map costs no strategy call at all, whatever the strategy: the residency check
    /// (`cachestat`) comes first.
    #[tokio::test]
    async fn a_resident_map_skips_even_a_strategy_that_checks_itself() {
        let (_dir, path) = temp_file(64 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 64 * 1024)]);

        let prefetcher = ConcurrentPrefetcher::new(RecordingStrategy::new(false), 1);
        let report = prefetcher.execute(&plan, &stores).await;

        assert!(prefetcher.strategy.calls.lock().unwrap().is_empty());
        assert_eq!(report.fully_resident.len(), 1);
    }

    /// A schedule over `n` maps of one file, with a budget read from `source`.
    fn schedule(n: usize, planned: i64, source: Option<BudgetSource>) -> Schedule {
        let path: Arc<Path> = Arc::from(Path::new("/x"));
        let items = (0..n)
            .map(|i| {
                let segment = MapSegment::new(&*path, i as u64 * 4096, 4096, 0);
                Item {
                    map_id: MapId::default(),
                    key: segment.key(),
                    path: path.clone(),
                    offset: i as i64 * 4096,
                    length: 4096,
                }
            })
            .collect();
        Schedule {
            items,
            sort: SortStrategy::None,
            cap: 256 << 20,
            cursor: 0,
            ready: std::collections::VecDeque::new(),
            budget: Budget::new(source, planned),
            report: WorkerReport::default(),
        }
    }

    /// Every map uncached, `size(at)` bytes of it, placed by `place(at)`.
    fn uncached(
        size: impl Fn(usize) -> u64,
        place: impl Fn(usize) -> Place,
    ) -> impl FnMut(&Item, usize) -> Probe {
        move |_, at| Probe::Uncached {
            planned: size(at),
            uncached: size(at),
            place: place(at),
        }
    }

    /// The budget is looked at again about `16 ln(budget / read)` times while it drains, once
    /// per segment, not once per read.
    #[test]
    fn the_budget_is_checked_by_share_not_per_read() {
        const READ: i64 = 4096;
        let start: i64 = 1 << 30;
        let consumed = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let seen = Arc::clone(&consumed);
        let source: BudgetSource = Arc::new(move || Some(start - seen.load(Ordering::Relaxed)));
        let mut schedule = schedule(1 << 20, start, Some(source));

        let mut reads = 0u64;
        while !schedule.finished() {
            schedule.cut(uncached(|_| READ as u64, Place::Plan));
            while schedule.ready.pop_front().is_some() {
                consumed.fetch_add(READ, Ordering::Relaxed);
                reads += 1;
            }
        }
        let checks = schedule.budget.checks;
        assert!(reads > 250_000, "read nearly the whole budget: {reads}");
        assert!(checks < 300, "checked {checks} times for {reads} reads");
        assert!(
            !schedule.report.report.not_reached.is_empty(),
            "stops once the budget is gone"
        );
    }

    /// A segment is one share of the budget as it stands when the segment is cut, so it
    /// shrinks when memory is taken between two segments.
    #[test]
    fn a_segment_follows_the_budget_as_it_changes() {
        let budget = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let seen = Arc::clone(&budget);
        let source: BudgetSource = Arc::new(move || Some(seen.load(Ordering::Relaxed)));
        let mut schedule = schedule(100, 16 * 10, Some(source));

        schedule.cut(uncached(|_| 1, Place::Plan));
        assert_eq!(schedule.ready.len(), 10, "1/16 of the plan's budget");
        schedule.ready.clear();

        budget.store(16 * 3, Ordering::Relaxed);
        schedule.cut(uncached(|_| 1, Place::Plan));
        assert_eq!(
            schedule.ready.len(),
            3,
            "another program took memory meanwhile"
        );
        schedule.ready.clear();

        budget.store(0, Ordering::Relaxed);
        schedule.cut(uncached(|_| 1, Place::Plan));
        assert!(schedule.ready.is_empty());
        assert_eq!(schedule.report.report.not_reached.len(), 87);
        assert!(schedule.finished());
    }

    /// Within a segment maps are read in place order; across segments the plan's (score)
    /// order holds, so a map is never read before one from an earlier segment.
    #[test]
    fn maps_are_reordered_only_within_their_segment() {
        // 4 maps per segment; places run backwards, so each segment comes out reversed.
        let mut schedule = schedule(12, 16 * 4, Some(Arc::new(|| Some(16 * 4))));
        let mut order = Vec::new();
        while !schedule.finished() {
            schedule.cut(uncached(|_| 1, |at| Place::Disk(0, 100 - at as u64)));
            order.extend(schedule.ready.drain(..).map(|ready| ready.at));
        }
        assert_eq!(order, vec![3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8]);
    }

    /// A large budget is still read in segments of at most the cap, so memory is looked at
    /// again every 256 MiB rather than every 1/16 of, say, 24 GiB.
    #[test]
    fn a_segment_never_exceeds_the_cap() {
        let budget = 24i64 << 30;
        let mut schedule = schedule(1000, budget, Some(Arc::new(move || Some(budget))));
        schedule.cut(uncached(|_| 1 << 20, Place::Plan));
        assert_eq!(
            schedule.ready.len(),
            256,
            "256 MiB of 1 MiB maps, not 1.5 GiB"
        );
    }

    /// A cap of 0 in the plan means none: the segment is 1/16 of the budget however large.
    #[test]
    fn a_plan_without_a_cap_cuts_by_share_alone() {
        let budget = 24i64 << 30;
        let mut schedule = schedule(2000, budget, Some(Arc::new(move || Some(budget))));
        schedule.cap = segment_cap(0);
        schedule.cut(uncached(|_| 1 << 20, Place::Plan));
        assert_eq!(schedule.ready.len(), 1536, "1/16 of 24 GiB in 1 MiB maps");
    }

    /// A map larger than the whole budget is skipped without looking at the budget again; the
    /// smaller ones after it are still read.
    #[test]
    fn a_map_larger_than_the_budget_does_not_cost_a_check() {
        let mut schedule = schedule(5, 1000, Some(Arc::new(|| Some(1000))));
        let sizes = [5000u64, 5000, 5000, 10, 10];
        schedule.cut(uncached(|at| sizes[at], Place::Plan));
        let ready: Vec<usize> = schedule.ready.iter().map(|ready| ready.at).collect();
        assert_eq!(ready, vec![3, 4]);
        assert_eq!(schedule.report.report.not_reached.len(), 3);
        assert_eq!(schedule.budget.checks, 0, "the plan's budget served");
    }

    /// A single map larger than one share but within the budget is read on its own segment
    /// rather than skipped.
    #[test]
    fn a_map_larger_than_a_share_is_read_alone() {
        let mut schedule = schedule(2, 1600, Some(Arc::new(|| Some(1600))));
        schedule.cut(uncached(|_| 500, Place::Plan));
        assert_eq!(schedule.ready.len(), 1);
    }

    /// Without memory statistics the plan is one segment: its own budget already bounded it.
    #[test]
    fn a_plan_without_a_memory_policy_is_one_segment() {
        let mut schedule = schedule(50, 0, None);
        schedule.cut(uncached(|_| 1 << 30, |at| Place::Disk(0, 100 - at as u64)));
        assert_eq!(schedule.ready.len(), 50);
        assert_eq!(schedule.ready.front().map(|ready| ready.at), Some(49));
    }

    /// Reads follow the strategy's order within a segment: here one segment of a never-read
    /// (sparse) file, whose maps the plan lists out of offset order.
    #[tokio::test]
    async fn reads_follow_the_sort_strategy_within_a_segment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.bin");
        File::create(&path).unwrap().set_len(1 << 20).unwrap();

        let mut stores = Stores::default();
        let offsets = [512 * 1024, 0, 256 * 1024];
        let maps = offsets
            .iter()
            .map(|offset| stores.ensure_map(MapSegment::new(&path, *offset, 4096, 0)))
            .collect();
        let mut plan = PrefetchPlan {
            maps,
            total_bytes: 3 * 4096,
            budget_bytes: 3 * 4096,
            ..PrefetchPlan::default()
        };

        for (sort, expected) in [
            (SortStrategy::None, vec![512 * 1024, 0, 256 * 1024]),
            (SortStrategy::Inode, vec![0, 256 * 1024, 512 * 1024]),
            (SortStrategy::Path, vec![0, 256 * 1024, 512 * 1024]),
        ] {
            plan.sort = sort;
            let prefetcher = ConcurrentPrefetcher::new(RecordingStrategy::new(false), 1);
            let _ = prefetcher.execute(&plan, &stores).await;
            let calls: Vec<i64> = prefetcher
                .strategy
                .calls
                .lock()
                .unwrap()
                .iter()
                .map(|(offset, _)| *offset)
                .collect();
            assert_eq!(calls, expected, "{sort:?}");
        }
    }

    /// Memory gone while reading: the rest of the plan is reported as not reached, neither
    /// fetched nor failed.
    #[tokio::test]
    async fn maps_after_the_budget_runs_out_are_not_reached() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for i in 0..4 {
            let path = dir.path().join(format!("f{i}"));
            std::fs::write(&path, vec![0u8; 4096]).unwrap();
            entries.push(path);
        }
        // Past the end of each file, so part of every map is uncached and must be reserved.
        let refs: Vec<(&Path, u64)> = entries.iter().map(|p| (p.as_path(), 1 << 20)).collect();
        let (stores, mut plan) = plan_for(&refs);
        plan.memory_policy = Some(config::MemoryPolicy::default());
        plan.budget_bytes = 0;

        let prefetcher = ConcurrentPrefetcher::new(RecordingStrategy::new(true), 2)
            .with_budget_source(Arc::new(|| Some(0)));
        let report = prefetcher.execute(&plan, &stores).await;

        assert_eq!(report.not_reached.len(), 4, "{report:?}");
        assert_eq!(report.fetched_bytes, 0);
        assert!(report.failures.is_empty());
        assert!(prefetcher.strategy.calls.lock().unwrap().is_empty());
    }

    /// Cold reads of real files in a shuffled ("score") order, as planned versus in disk order.
    /// Point `PRELOAD_BENCH_FILES` at a list of paths, one per line, on the disk to measure.
    /// Pages are dropped with `POSIX_FADV_DONTNEED`, which needs no privileges.
    #[tokio::test]
    #[ignore]
    async fn disk_order_against_plan_order_on_real_files() {
        use std::os::fd::AsRawFd;
        let Ok(list) = std::env::var("PRELOAD_BENCH_FILES") else {
            eprintln!("skipping: PRELOAD_BENCH_FILES is not set");
            return;
        };
        let paths: Vec<std::path::PathBuf> = std::fs::read_to_string(list)
            .unwrap()
            .lines()
            .map(Into::into)
            .collect();
        let mut stores = Stores::default();
        let mut maps = Vec::new();
        let mut total = 0u64;
        for path in &paths {
            let Ok(meta) = std::fs::metadata(path) else {
                continue;
            };
            maps.push(stores.ensure_map(MapSegment::new(path, 0, meta.len(), 0)));
            total += meta.len();
        }
        let evict = || {
            for path in &paths {
                if let Ok(file) = File::open(path) {
                    #[allow(unsafe_code)]
                    unsafe {
                        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
                    }
                }
            }
        };
        let mut plan = PrefetchPlan {
            maps,
            total_bytes: total,
            budget_bytes: total,
            ..PrefetchPlan::default()
        };
        for round in 0..2 {
            for sort in [
                SortStrategy::None,
                SortStrategy::Path,
                SortStrategy::Inode,
                SortStrategy::Block,
            ] {
                plan.sort = sort;
                evict();
                let started = std::time::Instant::now();
                let report = ConcurrentPrefetcher::new(ReadaheadStrategy, 1)
                    .execute(&plan, &stores)
                    .await;
                let took = started.elapsed();
                eprintln!(
                    "round {round} {sort:?}: {} maps, {:.1} MiB read in {:.2?} ({:.1} MiB/s)",
                    report.num_maps,
                    report.fetched_bytes as f64 / 1048576.0,
                    took,
                    report.fetched_bytes as f64 / 1048576.0 / took.as_secs_f64(),
                );
            }
        }
    }

    #[tokio::test]
    async fn every_map_is_processed_at_any_concurrency() {
        // Regression test. Building `buffer_unordered` inside the loop condition
        // drops the whole adapter every time one item is taken, and the others
        // running concurrently are silently thrown away. It does not surface at
        // concurrency = 1, so always check at 2 or more too.
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..20 {
            let path = dir.path().join(format!("f{i}.bin"));
            std::fs::write(&path, vec![0u8; 8192]).unwrap();
            paths.push(path);
        }
        let refs: Vec<(&std::path::Path, u64)> =
            paths.iter().map(|p| (p.as_path(), 8192u64)).collect();
        let (stores, plan) = plan_for(&refs);

        for concurrency in [1, 2, 4, 8, 16] {
            let report = ConcurrentPrefetcher::new(ReadaheadStrategy, concurrency)
                .execute(&plan, &stores)
                .await;
            assert_eq!(
                report.num_maps, 20,
                "only {} processed at concurrency={concurrency}",
                report.num_maps
            );
            assert!(report.failures.is_empty(), "concurrency={concurrency}");
        }
    }

    #[tokio::test]
    async fn one_bad_map_does_not_lose_the_others() {
        let (_dir, good) = temp_file(8192);
        let (stores, plan) = plan_for(&[
            (std::path::Path::new("/nonexistent/xtask-test"), 8192),
            (good.as_path(), 8192),
        ]);

        let report = ConcurrentPrefetcher::new(ReadaheadStrategy, 4)
            .execute(&plan, &stores)
            .await;
        assert_eq!(report.num_maps, 1);
        assert_eq!(report.failures.len(), 1);
    }

    #[test]
    fn uncached_ranges_of_a_resident_file_is_empty() {
        let (_dir, path) = temp_file(64 * 1024);
        let file = File::open(&path).unwrap();
        assert!(uncached_ranges(&file, 0, 64 * 1024).is_empty());
    }

    #[test]
    fn uncached_ranges_of_an_empty_span_is_empty() {
        let (_dir, path) = temp_file(4096);
        let file = File::open(&path).unwrap();
        assert!(uncached_ranges(&file, 0, 0).is_empty());
        assert!(uncached_ranges(&file, 0, -1).is_empty());
    }

    #[tokio::test]
    async fn madvise_reports_fetched_bytes_without_the_executor_filtering() {
        let (_dir, path) = temp_file(64 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 64 * 1024)]);

        let report = ConcurrentPrefetcher::new(MadviseStrategy, 1)
            .execute(&plan, &stores)
            .await;
        // Just written and resident, so there is no range to advise.
        assert_eq!(report.fetched_bytes, 0);
        assert_eq!(report.fully_resident.len(), 1);
    }
}
