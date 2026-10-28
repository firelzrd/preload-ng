#![deny(unsafe_code)]

//! Executes the plan.
//!
//! Concurrency control, narrowing with `mincore` and building the report are
//! gathered here, leaving each backend only the syscall itself
//! ([`FetchStrategy`]). There used to be two executors that differed only in
//! "whether the closure does its own mincore", and task spawning, concurrency
//! control and aggregation were written twice.

use crate::domain::{MapId, MapKey};
use crate::prefetch::strategy::FetchStrategy;
use crate::prefetch::{PrefetchPlan, PrefetchReport, Prefetcher};
use crate::stores::Stores;
use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{debug, info};

pub struct ConcurrentPrefetcher<S: FetchStrategy> {
    strategy: Arc<S>,
    concurrency: usize,
}

impl<S: FetchStrategy> ConcurrentPrefetcher<S> {
    pub fn new(strategy: S, concurrency: usize) -> Self {
        Self {
            strategy: Arc::new(strategy),
            concurrency: concurrency.max(1),
        }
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

/// Result of processing one map.
struct MapOutcome {
    /// Bytes actually fetched.
    fetched: u64,
    /// Bytes in the plan.
    planned: u64,
}

#[async_trait]
impl<S: FetchStrategy> Prefetcher for ConcurrentPrefetcher<S> {
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport {
        let mut report = PrefetchReport::default();
        let tasks = plan_tasks(plan, stores);

        // Build `buffer_unordered` once, outside the loop.
        //
        // This used to put `stream.by_ref().buffer_unordered(n).next().await`
        // in the while condition, which **rebuilds the adapter on every
        // iteration**. Once one item was taken, the adapter was dropped, and
        // the other futures running concurrently were thrown away with it.
        // With concurrency = 1 only one is queued at a time, so it never
        // surfaced, and since the default was 1 nobody noticed. At 2 or more,
        // most of the plan silently does not run.
        let mut stream = stream::iter(tasks)
            .map(|(map_id, map_key, path, offset, length)| {
                let strategy = Arc::clone(&self.strategy);
                // Returning actual reads per path requires returning the path
                // along with the spawn_blocking result. It is an `Arc` clone, so
                // the cost is negligible.
                let reported_path = Arc::clone(&path);
                async move {
                    let join = tokio::task::spawn_blocking(move || {
                        fetch_one(strategy.as_ref(), &path, offset, length)
                    })
                    .await;
                    match join {
                        Ok(result) => (map_id, map_key, reported_path, result),
                        Err(err) => (
                            map_id,
                            map_key,
                            reported_path,
                            Err(std::io::Error::other(err)),
                        ),
                    }
                }
            })
            .buffer_unordered(self.concurrency);

        while let Some((map_id, map_key, path, result)) = stream.next().await {
            match result {
                Ok(outcome) => {
                    report.num_maps += 1;
                    report.fetched_bytes = report.fetched_bytes.saturating_add(outcome.fetched);
                    report.skipped_cached_bytes = report
                        .skipped_cached_bytes
                        .saturating_add(outcome.planned.saturating_sub(outcome.fetched));
                    // Actual reads are also recorded per path. Different segments
                    // of the same file can be in the plan, so they are summed.
                    if outcome.fetched > 0 {
                        let slot = report.fetched_per_path.entry(path).or_insert(0u64);
                        *slot = slot.saturating_add(outcome.fetched);
                    }
                    // Not a single byte fetched = all pages resident. Do not check
                    // it again on the next tick.
                    if outcome.fetched == 0 && outcome.planned > 0 {
                        report.fully_resident.push(map_id);
                    }
                }
                Err(err) => {
                    debug!(?map_key, %err, "prefetch failed");
                    report.failures.push(map_key);
                }
            }
        }

        report.total_bytes = plan.total_bytes;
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

/// Processes one map.
///
/// The file is opened **only once** here. Previously `uncached_ranges` opened
/// it once and the strategy opened it again for every uncached range, so a
/// file with N ranges was opened N+1 times.
fn fetch_one<S: FetchStrategy + ?Sized>(
    strategy: &S,
    path: &Path,
    offset: i64,
    length: i64,
) -> std::io::Result<MapOutcome> {
    let planned = length.max(0) as u64;
    if planned == 0 {
        return Ok(MapOutcome {
            fetched: 0,
            planned: 0,
        });
    }

    let file = open_for_prefetch(path)?;

    if !strategy.wants_uncached_ranges() {
        // The strategy does its own residency check (madvise). Pass the whole
        // range and trust the returned byte count.
        let fetched = strategy.fetch(&file, offset, length)?;
        return Ok(MapOutcome { fetched, planned });
    }

    let ranges = uncached_ranges(&file, offset, length);
    let mut fetched = 0u64;
    for (range_offset, range_length) in ranges {
        fetched = fetched.saturating_add(strategy.fetch(&file, range_offset, range_length)?);
    }
    Ok(MapOutcome { fetched, planned })
}

#[allow(clippy::type_complexity)]
fn plan_tasks(plan: &PrefetchPlan, stores: &Stores) -> Vec<(MapId, MapKey, Arc<Path>, i64, i64)> {
    plan.maps
        .iter()
        .filter_map(|map_id| {
            let map = stores.maps.get(*map_id)?;
            Some((
                *map_id,
                map.key(),
                map.path.clone(),
                map.offset as i64,
                map.length as i64,
            ))
        })
        .collect()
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
        let (_dir, path) = temp_file(64 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 64 * 1024)]);

        let prefetcher = ConcurrentPrefetcher::new(RecordingStrategy::new(false), 1);
        let _ = prefetcher.execute(&plan, &stores).await;

        let calls = prefetcher.strategy.calls.lock().unwrap().clone();
        assert_eq!(calls, vec![(0, 64 * 1024)], "once for the whole range");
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
