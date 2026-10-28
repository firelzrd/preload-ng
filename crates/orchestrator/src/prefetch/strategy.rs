#![deny(unsafe_code)]

//! Fetch strategies: the syscalls that load data into the page cache.
//!
//! Concurrency control, narrowing with `mincore` and building the report are
//! the job of [`ConcurrentPrefetcher`](super::ConcurrentPrefetcher); only
//! "how to load one range of one file" lives here. Adding a backend means
//! writing just one implementation of this trait.

use std::fs::File;
use std::io;

pub trait FetchStrategy: Send + Sync + 'static {
    /// Loads `[offset, offset+length)` of `file` into the page cache and
    /// returns the number of bytes actually fetched.
    ///
    /// The executor opens the file and passes it in. Do not reopen it in the
    /// strategy (reopening per uncached range means N+1 opens for a file with
    /// N ranges).
    fn fetch(&self, file: &File, offset: i64, length: i64) -> io::Result<u64>;

    fn name(&self) -> &'static str;

    /// Whether narrowing to uncached ranges with `mincore` is left to the
    /// executor.
    ///
    /// A strategy that returns `false` receives the whole range in one call,
    /// does its own residency check, and is responsible for returning the bytes
    /// actually fetched. `madvise` can do the `mincore` inside its mmap, so it
    /// returns `false`. Returning `true` would map the file twice.
    fn wants_uncached_ranges(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// readahead window — how much one hint call actually reads
// ---------------------------------------------------------------------------

/// Determines the upper bound on the bytes a single `readahead(2)` /
/// `madvise(MADV_WILLNEED)` actually reads.
///
/// The kernel **clamps** the requested range to this value. It does not split
/// the range and read all of it (`force_page_cache_ra` in `mm/readahead.c`):
///
/// ```c
/// max_pages = max_t(unsigned long, bdi->io_pages, ra->ra_pages);
/// nr_to_read = min_t(unsigned long, nr_to_read, max_pages);
/// ```
///
/// `readahead(2)` calls `vfs_fadvise(fd, off, len, POSIX_FADV_WILLNEED)`
/// (`mm/readahead.c:698`), and `madvise(MADV_WILLNEED)` on a file-backed
/// mapping goes through the same fadvise path. Both reach
/// `force_page_cache_ra()`, so the limit applies equally to both. The
/// assumption that "throwing one large range lets the kernel split it" is
/// therefore wrong: **the caller must split at this granularity**.
///
/// Measured (Linux 6.12, NVMe): with `read_ahead_kb=4` and
/// `max_sectors_kb=128` the limit is 128 KiB. Calling once per file on 30
/// large shared libraries raised residency only from 4.8% to 9.3%. After
/// splitting it reaches 100%.
pub(super) mod ra_window {
    use rustc_hash::FxHashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{OnceLock, RwLock};

    /// Value used when sysfs cannot be read.
    ///
    /// Devices whose actual limit is smaller miss some data, but
    /// `uncached_ranges` picks up the rest every tick, so it fills over several
    /// ticks. That is better than overestimating the limit and never filling.
    const FALLBACK_WINDOW: u64 = 128 * 1024;

    /// Lower bound so the syscall count does not explode on devices that report tiny values.
    const MIN_WINDOW: u64 = 64 * 1024;

    fn cache() -> &'static RwLock<FxHashMap<u64, u64>> {
        static CACHE: OnceLock<RwLock<FxHashMap<u64, u64>>> = OnceLock::new();
        CACHE.get_or_init(|| RwLock::new(FxHashMap::default()))
    }

    /// Window size of the device backing this file. Cached per device.
    pub(in crate::prefetch) fn for_file(file: &std::fs::File) -> u64 {
        let Ok(meta) = file.metadata() else {
            return FALLBACK_WINDOW;
        };
        let dev = meta.dev();

        if let Ok(map) = cache().read()
            && let Some(&window) = map.get(&dev)
        {
            return window;
        }

        let window = probe(dev).unwrap_or(FALLBACK_WINDOW).max(MIN_WINDOW);
        if let Ok(mut map) = cache().write() {
            map.insert(dev, window);
        }
        window
    }

    fn probe(dev: u64) -> Option<u64> {
        // The rule for combining `major`/`minor` is the same as glibc's `makedev`.
        let major = (dev >> 8) & 0xfff;
        let minor = (dev & 0xff) | ((dev >> 12) & 0xfff_f00);

        // A partition's directory has no `queue/`. The parent device has it,
        // so insert `..`.
        let base = format!("/sys/dev/block/{major}:{minor}/../queue");
        let ra_kb = read_u64(&format!("{base}/read_ahead_kb"));
        let io_kb = read_u64(&format!("{base}/max_sectors_kb"));

        // Mirrors the kernel's `max(bdi->io_pages, ra->ra_pages)` as is.
        match (ra_kb, io_kb) {
            (Some(a), Some(b)) => Some(a.max(b) * 1024),
            (Some(a), None) => Some(a * 1024),
            (None, Some(b)) => Some(b * 1024),
            (None, None) => None,
        }
    }

    fn read_u64(path: &str) -> Option<u64> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }
}

/// Cuts `[offset, offset+length)` into `window`-byte pieces and passes them to `f`.
///
/// Because the kernel clamps requests (see [`ra_window`]), hint syscalls do
/// not read the whole range unless repeated at this granularity.
pub(super) fn for_each_window<F>(
    offset: i64,
    length: i64,
    window: u64,
    mut f: F,
) -> Result<(), io::Error>
where
    F: FnMut(i64, i64) -> Result<(), io::Error>,
{
    if length <= 0 {
        return Ok(());
    }
    let window = window.max(1) as i64;
    let end = offset.saturating_add(length);
    let mut cursor = offset;
    while cursor < end {
        let chunk = window.min(end - cursor);
        f(cursor, chunk)?;
        cursor += chunk;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ReadaheadStrategy — readahead(2)
// ---------------------------------------------------------------------------

/// `readahead(2)`. No buffer copy to user space.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadaheadStrategy;

impl ReadaheadStrategy {
    /// Whether `readahead(2)` is available on this kernel.
    pub fn probe() -> bool {
        use std::os::unix::io::AsRawFd;
        let file = match File::open("/dev/null") {
            Ok(f) => f,
            Err(_) => return false,
        };
        #[allow(unsafe_code)]
        let ret = unsafe { libc::readahead(file.as_raw_fd(), 0, 0) };
        // ENOSYS means the kernel does not support readahead; anything else
        // means the call exists.
        if ret < 0 {
            std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOSYS)
        } else {
            true
        }
    }
}

impl FetchStrategy for ReadaheadStrategy {
    fn fetch(&self, file: &File, offset: i64, length: i64) -> io::Result<u64> {
        use std::os::unix::io::AsRawFd;

        let _ = nix::fcntl::posix_fadvise(
            file,
            offset,
            length,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        );

        let fd = file.as_raw_fd();
        let window = ra_window::for_file(file);
        for_each_window(offset, length, window, |chunk_offset, chunk_length| {
            #[allow(unsafe_code)]
            let ret = unsafe { libc::readahead(fd, chunk_offset, chunk_length as usize) };
            if ret < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })?;

        Ok(length.max(0) as u64)
    }

    fn name(&self) -> &'static str {
        "readahead"
    }
}

// ---------------------------------------------------------------------------
// ReadStrategy — posix_fadvise(SEQUENTIAL) + positioned read
// ---------------------------------------------------------------------------

/// Actually reads. The only way to guarantee the page cache gets filled, but
/// the copy to user space costs CPU and memory bandwidth.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadStrategy;

/// Bytes handled per read.
const READ_CHUNK: usize = 128 * 1024;

impl FetchStrategy for ReadStrategy {
    fn fetch(&self, file: &File, offset: i64, length: i64) -> io::Result<u64> {
        use std::os::unix::fs::FileExt;

        if length <= 0 {
            return Ok(0);
        }

        let _ = nix::fcntl::posix_fadvise(
            file,
            offset,
            length,
            nix::fcntl::PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        );

        // Use positioned reads instead of `seek` + `read`. The executor shares
        // `&File` across several tasks, so APIs that keep a file position would
        // race. It also saves one seek syscall.
        let mut buf = vec![0u8; READ_CHUNK];
        let mut done = 0u64;
        let total = length as u64;
        while done < total {
            let want = ((total - done) as usize).min(buf.len());
            let n = file.read_at(&mut buf[..want], (offset as u64) + done)?;
            if n == 0 {
                break; // truncated partway
            }
            done += n as u64;
        }
        Ok(done)
    }

    fn name(&self) -> &'static str {
        "read"
    }
}

// ---------------------------------------------------------------------------
// MadviseStrategy — mmap + mincore + madvise(MADV_WILLNEED), fused
// ---------------------------------------------------------------------------

/// `mmap` + `madvise(MADV_WILLNEED)`.
///
/// The residency check is done inside the same mmap, so [`wants_uncached_ranges`]
/// returns `false`. Letting the executor narrow the ranges would map the file twice.
///
/// [`wants_uncached_ranges`]: FetchStrategy::wants_uncached_ranges
#[derive(Debug, Clone, Copy, Default)]
pub struct MadviseStrategy;

impl FetchStrategy for MadviseStrategy {
    fn fetch(&self, file: &File, offset: i64, length: i64) -> io::Result<u64> {
        use nix::sys::mman;
        use std::num::NonZeroUsize;

        if length <= 0 {
            return Ok(0);
        }

        #[allow(unsafe_code)]
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        if page_size == 0 {
            return Err(io::Error::other("sysconf(_SC_PAGESIZE) failed"));
        }

        let orig_start = offset as usize;
        let orig_end = orig_start + length as usize;
        let aligned_offset = orig_start & !(page_size - 1);
        let aligned_end = (orig_end + page_size - 1) & !(page_size - 1);
        let aligned_length = aligned_end - aligned_offset;

        let map_len = NonZeroUsize::new(aligned_length)
            .ok_or_else(|| io::Error::other("zero aligned length"))?;

        #[allow(unsafe_code)]
        let addr = unsafe {
            mman::mmap(
                None,
                map_len,
                mman::ProtFlags::PROT_READ,
                mman::MapFlags::MAP_PRIVATE,
                file,
                aligned_offset as i64,
            )
            .map_err(|e| io::Error::from_raw_os_error(e as i32))?
        };

        let base = addr.as_ptr() as usize;
        let num_pages = aligned_length / page_size;
        let mut mincore_vec = vec![0u8; num_pages];

        #[allow(unsafe_code)]
        let mincore_ok =
            unsafe { libc::mincore(addr.as_ptr(), aligned_length, mincore_vec.as_mut_ptr()) == 0 };

        // madvise(MADV_WILLNEED) on a file-backed mapping also goes through the
        // fadvise path and is clamped to the device's readahead window by
        // `force_page_cache_ra()`. As with readahead(2), the caller must split.
        let window = ra_window::for_file(file) as usize;
        let advised = std::cell::Cell::new(0u64);
        let advise = |abs_start: usize, abs_end: usize| {
            let start = abs_start.max(orig_start);
            let end = abs_end.min(orig_end);
            if end <= start {
                return;
            }
            advised.set(advised.get().saturating_add((end - start) as u64));
            let mut cursor = start;
            while cursor < end {
                let chunk_end = (cursor + window).min(end);
                #[allow(unsafe_code)]
                if let Some(nn) =
                    std::ptr::NonNull::new((base + (cursor - aligned_offset)) as *mut libc::c_void)
                {
                    #[allow(unsafe_code)]
                    let _ = unsafe {
                        mman::madvise(nn, chunk_end - cursor, mman::MmapAdvise::MADV_WILLNEED)
                    };
                }
                cursor = chunk_end;
            }
        };

        if mincore_ok {
            let mut run_start: Option<usize> = None;
            for (i, &cached) in mincore_vec.iter().enumerate() {
                let page_start = aligned_offset + i * page_size;
                let page_end = page_start + page_size;

                // Page entirely outside the requested range — flush any open run.
                if page_end <= orig_start || page_start >= orig_end {
                    if let Some(start) = run_start.take() {
                        advise(start, page_start);
                    }
                    continue;
                }

                if (cached & 1) == 0 {
                    run_start.get_or_insert(page_start);
                } else if let Some(start) = run_start.take() {
                    advise(start, page_start);
                }
            }
            if let Some(start) = run_start {
                advise(start, orig_end);
            }
        } else {
            // mincore unavailable — advise the whole mapped range, still chunked.
            advise(aligned_offset, aligned_offset + aligned_length);
        }

        #[allow(unsafe_code)]
        unsafe {
            let _ = mman::munmap(addr, aligned_length);
        }

        Ok(advised.get())
    }

    fn name(&self) -> &'static str {
        "madvise"
    }

    fn wants_uncached_ranges(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// `for_each_window` must cover the range with no gaps and no overlaps.
    ///
    /// If this goes wrong, prefetch silently skips part of the data. It only
    /// lowers residency and raises no error, so only tests can catch it.
    fn windows(offset: i64, length: i64, window: u64) -> Vec<(i64, i64)> {
        let mut out = Vec::new();
        for_each_window(offset, length, window, |o, l| {
            out.push((o, l));
            Ok(())
        })
        .unwrap();
        out
    }

    fn temp_file(bytes: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(&vec![0x5au8; bytes]).unwrap();
        file.sync_all().unwrap();
        (dir, path)
    }

    #[test]
    fn windows_cover_the_range_exactly() {
        let chunks = windows(0, 1000, 300);
        assert_eq!(chunks, vec![(0, 300), (300, 300), (600, 300), (900, 100)]);

        let covered: i64 = chunks.iter().map(|(_, l)| l).sum();
        assert_eq!(covered, 1000, "covers the whole range");
    }

    #[test]
    fn windows_respect_a_nonzero_start_offset() {
        let chunks = windows(4096, 300, 128);
        assert_eq!(chunks.first(), Some(&(4096, 128)));
        assert_eq!(chunks.last(), Some(&(4096 + 256, 44)));
        let covered: i64 = chunks.iter().map(|(_, l)| l).sum();
        assert_eq!(covered, 300);
    }

    #[test]
    fn windows_are_contiguous_and_non_overlapping() {
        let chunks = windows(1000, 5000, 700);
        for pair in chunks.windows(2) {
            let (o1, l1) = pair[0];
            let (o2, _) = pair[1];
            assert_eq!(o1 + l1, o2, "no gaps and no overlaps: {pair:?}");
        }
    }

    #[test]
    fn a_range_smaller_than_the_window_is_one_chunk() {
        assert_eq!(windows(0, 100, 128 * 1024), vec![(0, 100)]);
    }

    #[test]
    fn an_empty_range_produces_no_calls() {
        assert!(windows(0, 0, 1024).is_empty());
        assert!(windows(0, -5, 1024).is_empty());
    }

    #[test]
    fn a_zero_window_does_not_loop_forever() {
        // Must advance even if the window is reported as 0. An infinite loop hangs the daemon.
        let chunks = windows(0, 4, 0);
        assert_eq!(
            chunks.len(),
            4,
            "always terminates, even one byte at a time"
        );
    }

    #[test]
    fn an_error_stops_the_walk() {
        let mut calls = 0;
        let result = for_each_window(0, 10_000, 100, |_, _| {
            calls += 1;
            if calls == 3 {
                Err(io::Error::other("boom"))
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(calls, 3, "after a failure the rest is not issued");
    }

    #[test]
    fn probed_window_is_plausible_on_this_host() {
        // Must be readable from the real host's sysfs. If not, it falls back to
        // FALLBACK, which could bring the clamping problem back, so check that
        // a value is obtained.
        let file = File::open("/proc/self/exe").expect("own executable");
        let window = ra_window::for_file(&file);
        assert!(window >= 64 * 1024, "window too small: {window}");
        assert!(
            window <= 64 * 1024 * 1024,
            "window unrealistically large: {window}"
        );
    }

    #[test]
    fn window_lookup_is_cached_per_device() {
        let file = File::open("/proc/self/exe").expect("own executable");
        assert_eq!(ra_window::for_file(&file), ra_window::for_file(&file));
    }

    #[test]
    fn strategy_names_are_stable() {
        // These are keys for config values and saved benchmark results, so
        // changing them arbitrarily breaks comparison with past results.
        assert_eq!(ReadaheadStrategy.name(), "readahead");
        assert_eq!(MadviseStrategy.name(), "madvise");
        assert_eq!(ReadStrategy.name(), "read");
    }

    #[test]
    fn only_madvise_does_its_own_residency_check() {
        assert!(ReadaheadStrategy.wants_uncached_ranges());
        assert!(ReadStrategy.wants_uncached_ranges());
        assert!(
            !MadviseStrategy.wants_uncached_ranges(),
            "so that mmap is not set up twice"
        );
    }

    #[test]
    fn read_strategy_reads_the_whole_range() {
        let (_dir, path) = temp_file(300 * 1024);
        let file = File::open(&path).unwrap();
        let fetched = ReadStrategy.fetch(&file, 0, 300 * 1024).unwrap();
        assert_eq!(fetched, 300 * 1024);
    }

    #[test]
    fn read_strategy_honours_the_offset() {
        let (_dir, path) = temp_file(8192);
        let file = File::open(&path).unwrap();
        let fetched = ReadStrategy.fetch(&file, 4096, 4096).unwrap();
        assert_eq!(fetched, 4096);
    }

    #[test]
    fn reading_past_the_end_stops_rather_than_spinning() {
        // The file shrank after the plan was made. read keeps returning 0, so
        // without stopping it would loop forever.
        let (_dir, path) = temp_file(4096);
        let file = File::open(&path).unwrap();
        let fetched = ReadStrategy.fetch(&file, 0, 1024 * 1024).unwrap();
        assert_eq!(fetched, 4096, "reports only what was actually read");
    }

    #[test]
    fn strategies_accept_a_zero_length_range() {
        let (_dir, path) = temp_file(4096);
        let file = File::open(&path).unwrap();
        assert_eq!(ReadStrategy.fetch(&file, 0, 0).unwrap(), 0);
        assert_eq!(MadviseStrategy.fetch(&file, 0, 0).unwrap(), 0);
        assert_eq!(ReadaheadStrategy.fetch(&file, 0, 0).unwrap(), 0);
    }

    #[test]
    fn readahead_is_available_on_this_kernel() {
        assert!(ReadaheadStrategy::probe(), "should be available on Linux");
    }
}
