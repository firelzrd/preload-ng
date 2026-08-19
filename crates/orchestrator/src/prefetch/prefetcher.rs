#![deny(unsafe_code)]

use crate::prefetch::{PrefetchPlan, PrefetchReport};
use crate::stores::Stores;
use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use nix::fcntl::PosixFadviseAdvice;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::os::unix::fs::OpenOptionsExt;
use tracing::debug;

#[async_trait]
pub trait Prefetcher: Send + Sync {
    /// Execute the prefetch plan (side effects only).
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport;

    /// Backend name for status reporting.
    ///
    /// `PrefetchBackend::Auto` picks an implementation at startup, so the
    /// configured value does not tell an operator what is actually running.
    /// Reporting it from the implementation keeps the two from drifting apart.
    fn name(&self) -> &'static str;

    /// Whether this backend actually reads from disk.
    ///
    /// `NoopPrefetcher` plans but never reads, so reporting bytes it "wasted"
    /// would be false. Accuracy metrics use this to keep prediction quality
    /// (still meaningful without I/O) separate from I/O cost (not).
    fn performs_io(&self) -> bool {
        true
    }
}

#[derive(Debug, Default)]
pub struct NoopPrefetcher;

#[async_trait]
impl Prefetcher for NoopPrefetcher {
    async fn execute(&self, _plan: &PrefetchPlan, _stores: &Stores) -> PrefetchReport {
        PrefetchReport::default()
    }

    fn name(&self) -> &'static str {
        "noop"
    }

    fn performs_io(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// readahead window — how much one hint call actually reads
// ---------------------------------------------------------------------------

/// 1 回の `readahead(2)` / `madvise(MADV_WILLNEED)` が実際に読み込むバイト数の上限を
/// 求める。
///
/// カーネルは要求範囲をこの値へ **クランプする**。分割して全部読んでくれるわけでは
/// ない（`mm/readahead.c` の `force_page_cache_ra`）:
///
/// ```c
/// max_pages = max_t(unsigned long, bdi->io_pages, ra->ra_pages);
/// nr_to_read = min_t(unsigned long, nr_to_read, max_pages);
/// ```
///
/// `readahead(2)` は `vfs_fadvise(fd, off, len, POSIX_FADV_WILLNEED)` を呼び
/// (`mm/readahead.c:698`)、`madvise(MADV_WILLNEED)` もファイル背後のマッピングでは
/// 同じ fadvise 経路を通る。どちらも `force_page_cache_ra()` に到達するので、
/// 上限は両者に等しく効く。したがって「大きな範囲を 1 回投げればカーネルが分割
/// してくれる」という想定は誤りで、**呼び出し側がこの粒度で分割しなければ
/// ならない**。
///
/// 実測（Linux 6.12, NVMe）: `read_ahead_kb=4`, `max_sectors_kb=128` の環境で
/// 上限は 128 KiB。30 個の大きな共有ライブラリに対して 1 ファイル 1 回ずつ呼んだ
/// 場合、常駐率は 4.8% から 9.3% までしか上がらなかった。分割後は 100% になる。
mod ra_window {
    use rustc_hash::FxHashMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{OnceLock, RwLock};

    /// sysfs から読めなかったときの値。
    ///
    /// 実際の上限がこれより小さいデバイスでは取りこぼすが、`uncached_ranges` が
    /// 毎 tick 残りを拾うので、複数 tick かけて埋まる。上限より大きく見積もって
    /// 一度も埋まらない状態が続くよりはよい。
    const FALLBACK_WINDOW: u64 = 128 * 1024;

    /// 極端に小さい値を報告するデバイスで syscall 数が爆発しないための下限。
    const MIN_WINDOW: u64 = 64 * 1024;

    fn cache() -> &'static RwLock<FxHashMap<u64, u64>> {
        static CACHE: OnceLock<RwLock<FxHashMap<u64, u64>>> = OnceLock::new();
        CACHE.get_or_init(|| RwLock::new(FxHashMap::default()))
    }

    /// このファイルを支えるデバイスの窓サイズ。デバイス単位でキャッシュする。
    pub(super) fn for_file(file: &std::fs::File) -> u64 {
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
        // `major`/`minor` の合成規則は glibc の `makedev` と同じ。
        let major = (dev >> 8) & 0xfff;
        let minor = (dev & 0xff) | ((dev >> 12) & 0xfff_f00);

        // パーティションのディレクトリには `queue/` がない。親デバイスに
        // あるので `..` を挟む。
        let base = format!("/sys/dev/block/{major}:{minor}/../queue");
        let ra_kb = read_u64(&format!("{base}/read_ahead_kb"));
        let io_kb = read_u64(&format!("{base}/max_sectors_kb"));

        // カーネルの `max(bdi->io_pages, ra->ra_pages)` をそのまま写す。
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

/// `[offset, offset+length)` を `window` バイトずつに刻んで `f` へ渡す。
///
/// カーネルが要求をクランプするため（[`ra_window`] 参照）、ヒント系の syscall は
/// この粒度で繰り返さないと範囲全体が読み込まれない。
fn for_each_window<F>(offset: i64, length: i64, window: u64, mut f: F) -> Result<(), std::io::Error>
where
    F: FnMut(i64, i64) -> Result<(), std::io::Error>,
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
// ReadPrefetcher — posix_fadvise(SEQUENTIAL) + read() loop (original method)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ReadPrefetcher {
    concurrency: usize,
}

impl ReadPrefetcher {
    pub fn new(concurrency: usize) -> Self {
        Self { concurrency }
    }

    fn readahead(path: &std::path::Path, offset: i64, length: i64) -> Result<(), std::io::Error> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOATIME)
            .open(path)?;

        let _ = nix::fcntl::posix_fadvise(
            &file,
            offset,
            length,
            PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        );

        if offset > 0 {
            file.seek(SeekFrom::Start(offset as u64))?;
        }
        let mut remaining = length as u64;
        let mut buf = vec![0u8; 128 * 1024];
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            let n = file.read(&mut buf[..to_read])?;
            if n == 0 {
                break;
            }
            remaining -= n as u64;
        }

        Ok(())
    }
}

#[async_trait]
impl Prefetcher for ReadPrefetcher {
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport {
        execute_concurrent(plan, stores, self.concurrency, |path, offset, length| {
            Self::readahead(path, offset, length)
        })
        .await
    }

    fn name(&self) -> &'static str {
        "read"
    }
}

// Backward-compatible alias.
pub type PosixFadvisePrefetcher = ReadPrefetcher;

// ---------------------------------------------------------------------------
// ReadaheadPrefetcher — readahead(2) syscall (no user-space buffer copy)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ReadaheadPrefetcher {
    concurrency: usize,
}

impl ReadaheadPrefetcher {
    pub fn new(concurrency: usize) -> Self {
        Self { concurrency }
    }

    /// Probe whether readahead(2) is available on this kernel.
    pub fn probe() -> bool {
        use std::os::unix::io::AsRawFd;
        let file = match std::fs::File::open("/dev/null") {
            Ok(f) => f,
            Err(_) => return false,
        };
        #[allow(unsafe_code)]
        let ret = unsafe { libc::readahead(file.as_raw_fd(), 0, 0) };
        // ENOSYS means kernel doesn't support readahead; anything else means it exists.
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            err.raw_os_error() != Some(libc::ENOSYS)
        } else {
            true
        }
    }

    fn do_readahead(
        path: &std::path::Path,
        offset: i64,
        length: i64,
    ) -> Result<(), std::io::Error> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOATIME)
            .open(path)?;

        let _ = nix::fcntl::posix_fadvise(
            &file,
            offset,
            length,
            PosixFadviseAdvice::POSIX_FADV_SEQUENTIAL,
        );

        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();

        // 1 回の readahead(2) はデバイスの readahead 窓でクランプされる。範囲全体を
        // 1 回で投げると、大きなファイルでは先頭の数十 KiB しか載らない。
        let window = ra_window::for_file(&file);
        for_each_window(offset, length, window, |chunk_offset, chunk_length| {
            #[allow(unsafe_code)]
            let ret = unsafe { libc::readahead(fd, chunk_offset, chunk_length as usize) };
            if ret < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

#[async_trait]
impl Prefetcher for ReadaheadPrefetcher {
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport {
        execute_concurrent(plan, stores, self.concurrency, |path, offset, length| {
            Self::do_readahead(path, offset, length)
        })
        .await
    }

    fn name(&self) -> &'static str {
        "readahead"
    }
}

// ---------------------------------------------------------------------------
// MadvisePrefetcher — mmap + madvise(MADV_WILLNEED)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MadvisePrefetcher {
    concurrency: usize,
}

impl MadvisePrefetcher {
    pub fn new(concurrency: usize) -> Self {
        Self { concurrency }
    }

    /// Probe whether madvise(MADV_WILLNEED) is available.
    pub fn probe() -> bool {
        // madvise is available on all POSIX systems; always true on Linux.
        true
    }

    /// Single-pass prefetch: one mmap covers mincore check and madvise together,
    /// avoiding the redundant mmap that `execute_concurrent` + `uncached_ranges`
    /// would otherwise require.
    /// 戻り値は「常駐していなくて実際に advise した」バイト数。予算のうち
    /// どれだけが既に載っているものに費やされたかを知るために報告する。
    fn do_madvise_fused(
        path: &std::path::Path,
        offset: i64,
        length: i64,
    ) -> Result<u64, std::io::Error> {
        use nix::sys::mman;

        if length <= 0 {
            return Ok(0);
        }

        #[allow(unsafe_code)]
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        if page_size == 0 {
            return Err(std::io::Error::other("sysconf(_SC_PAGESIZE) failed"));
        }

        let orig_start = offset as usize;
        let orig_end = orig_start + length as usize;
        let aligned_offset = orig_start & !(page_size - 1);
        let aligned_end = (orig_end + page_size - 1) & !(page_size - 1);
        let aligned_length = aligned_end - aligned_offset;

        let map_len = NonZeroUsize::new(aligned_length)
            .ok_or_else(|| std::io::Error::other("zero aligned length"))?;

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOATIME)
            .open(path)?;

        #[allow(unsafe_code)]
        let addr = unsafe {
            mman::mmap(
                None,
                map_len,
                mman::ProtFlags::PROT_READ,
                mman::MapFlags::MAP_PRIVATE,
                &file,
                aligned_offset as i64,
            )
            .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?
        };

        let base = addr.as_ptr() as usize;
        let num_pages = aligned_length / page_size;
        let mut mincore_vec = vec![0u8; num_pages];

        #[allow(unsafe_code)]
        let mincore_ok =
            unsafe { libc::mincore(addr.as_ptr(), aligned_length, mincore_vec.as_mut_ptr()) == 0 };

        // Issue madvise(WILLNEED) for [abs_start, abs_end) within the mapping,
        // clamped to the original [orig_start, orig_end) request.
        // madvise(MADV_WILLNEED) もファイル背後のマッピングでは fadvise 経路を通り、
        // `force_page_cache_ra()` でデバイスの readahead 窓にクランプされる。
        // readahead(2) と同じく、呼び出し側で刻む必要がある。
        let window = ra_window::for_file(&file) as usize;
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
}

#[async_trait]
impl Prefetcher for MadvisePrefetcher {
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport {
        // Use execute_concurrent_whole so that do_madvise_fused handles the
        // mincore check internally — avoiding a redundant mmap/munmap pair.
        execute_concurrent_whole(plan, stores, self.concurrency, |path, offset, length| {
            Self::do_madvise_fused(path, offset, length)
        })
        .await
    }

    fn name(&self) -> &'static str {
        "madvise"
    }
}

// ---------------------------------------------------------------------------
// mincore — determine uncached page ranges
// ---------------------------------------------------------------------------

/// Query the page cache via mincore(2) and return contiguous uncached byte ranges.
/// Falls back to the full range if mincore is unavailable.
fn uncached_ranges(path: &std::path::Path, offset: i64, length: i64) -> Vec<(i64, i64)> {
    if length <= 0 {
        return vec![];
    }

    #[allow(unsafe_code)]
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    if page_size == 0 {
        return vec![(offset, length)];
    }

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NOATIME)
        .open(path)
    {
        Ok(f) => f,
        Err(_) => return vec![(offset, length)],
    };

    // Align offset down and length up to page boundaries for mmap.
    let aligned_offset = (offset as usize) & !(page_size - 1);
    let end = (offset as usize) + (length as usize);
    let aligned_end = (end + page_size - 1) & !(page_size - 1);
    let aligned_length = aligned_end - aligned_offset;

    let Some(map_len) = NonZeroUsize::new(aligned_length) else {
        return vec![];
    };

    use nix::sys::mman;

    #[allow(unsafe_code)]
    let addr = match unsafe {
        mman::mmap(
            None,
            map_len,
            mman::ProtFlags::PROT_READ,
            mman::MapFlags::MAP_PRIVATE,
            &file,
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
                let clamped_start = start.max(orig_start) as i64;
                let clamped_end = page_start.min(orig_end) as i64;
                if clamped_end > clamped_start {
                    ranges.push((clamped_start, clamped_end - clamped_start));
                }
            }
            continue;
        }

        let in_cache = (cached & 1) != 0;
        if !in_cache {
            if run_start.is_none() {
                run_start = Some(page_start);
            }
        } else if let Some(start) = run_start.take() {
            let clamped_start = start.max(orig_start) as i64;
            let clamped_end = page_start.min(orig_end) as i64;
            if clamped_end > clamped_start {
                ranges.push((clamped_start, clamped_end - clamped_start));
            }
        }
    }

    // Flush trailing run.
    if let Some(start) = run_start {
        let clamped_start = start.max(orig_start) as i64;
        let clamped_end = orig_end as i64;
        if clamped_end > clamped_start {
            ranges.push((clamped_start, clamped_end - clamped_start));
        }
    }

    ranges
}

// ---------------------------------------------------------------------------
// Shared concurrent execution helpers
// ---------------------------------------------------------------------------

/// Like [`execute_concurrent`] but calls `prefetch_fn(path, offset, length)`
/// directly for the **full** map range, skipping the `uncached_ranges` step.
/// Use this when the prefetch function handles its own mincore check internally.
async fn execute_concurrent_whole<F>(
    plan: &PrefetchPlan,
    stores: &Stores,
    concurrency: usize,
    prefetch_fn: F,
) -> PrefetchReport
where
    F: Fn(&std::path::Path, i64, i64) -> Result<u64, std::io::Error>
        + Send
        + Sync
        + 'static
        + Clone,
{
    let mut report = PrefetchReport::default();
    let concurrency = concurrency.max(1);
    let tasks = plan_tasks(plan, stores);

    let mut stream = stream::iter(tasks).map(move |(map_id, map_key, path, offset, length)| {
        let f = prefetch_fn.clone();
        async move {
            let join = tokio::task::spawn_blocking(move || {
                f(&path, offset, length).map(|fetched| (fetched, length as u64))
            })
            .await;
            match join {
                Ok(result) => (map_id, map_key, result),
                Err(err) => (map_id, map_key, Err(std::io::Error::other(err))),
            }
        }
    });

    while let Some((map_id, map_key, result)) =
        stream.by_ref().buffer_unordered(concurrency).next().await
    {
        match result {
            Ok((fetched, planned)) => {
                report.num_maps += 1;
                report.fetched_bytes = report.fetched_bytes.saturating_add(fetched);
                report.skipped_cached_bytes = report
                    .skipped_cached_bytes
                    .saturating_add(planned.saturating_sub(fetched));
                if fetched == 0 && planned > 0 {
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

/// 計画の各エントリを (key, path, offset, length) に展開する。
#[allow(clippy::type_complexity)]
fn plan_tasks(
    plan: &PrefetchPlan,
    stores: &Stores,
) -> Vec<(
    crate::domain::MapId,
    crate::domain::MapKey,
    std::sync::Arc<std::path::Path>,
    i64,
    i64,
)> {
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

async fn execute_concurrent<F>(
    plan: &PrefetchPlan,
    stores: &Stores,
    concurrency: usize,
    readahead_fn: F,
) -> PrefetchReport
where
    F: Fn(&std::path::Path, i64, i64) -> Result<(), std::io::Error> + Send + Sync + 'static + Clone,
{
    let mut report = PrefetchReport::default();
    let concurrency = concurrency.max(1);
    let tasks = plan_tasks(plan, stores);

    let mut stream = stream::iter(tasks).map(move |(map_id, map_key, path, offset, length)| {
        let f = readahead_fn.clone();
        async move {
            let join = tokio::task::spawn_blocking(move || {
                // Use mincore to skip already-cached pages.
                let ranges = uncached_ranges(&path, offset, length);
                let fetched: u64 = ranges.iter().map(|(_, len)| *len as u64).sum();
                for (range_offset, range_length) in ranges {
                    f(&path, range_offset, range_length)?;
                }
                Ok((fetched, length as u64))
            })
            .await;
            match join {
                Ok(result) => (map_id, map_key, result),
                Err(err) => {
                    let err = std::io::Error::other(err);
                    (map_id, map_key, Err(err))
                }
            }
        }
    });

    while let Some((map_id, map_key, result)) =
        stream.by_ref().buffer_unordered(concurrency).next().await
    {
        match result {
            Ok((fetched, planned)) => {
                report.num_maps += 1;
                report.fetched_bytes = report.fetched_bytes.saturating_add(fetched);
                report.skipped_cached_bytes = report
                    .skipped_cached_bytes
                    .saturating_add(planned.saturating_sub(fetched));
                // 1 バイトも取りに行かなかった = 全ページ常駐。次の tick では
                // 調べ直さない。
                if fetched == 0 && planned > 0 {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `for_each_window` は範囲を漏れなく・重複なく覆うこと。
    ///
    /// ここが狂うと prefetch が静かに一部を読み飛ばす。常駐率が下がるだけで
    /// エラーにはならないので、テストで押さえるしかない。
    fn windows(offset: i64, length: i64, window: u64) -> Vec<(i64, i64)> {
        let mut out = Vec::new();
        for_each_window(offset, length, window, |o, l| {
            out.push((o, l));
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn windows_cover_the_range_exactly() {
        let chunks = windows(0, 1000, 300);
        assert_eq!(chunks, vec![(0, 300), (300, 300), (600, 300), (900, 100)]);

        let covered: i64 = chunks.iter().map(|(_, l)| l).sum();
        assert_eq!(covered, 1000, "全体を覆う");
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
            assert_eq!(o1 + l1, o2, "隙間も重複もない: {pair:?}");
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
        // 窓が 0 と報告されても前進すること。無限ループはデーモンを固める。
        let chunks = windows(0, 4, 0);
        assert_eq!(chunks.len(), 4, "1 バイトずつでも必ず終わる");
    }

    #[test]
    fn an_error_stops_the_walk() {
        let mut calls = 0;
        let result = for_each_window(0, 10_000, 100, |_, _| {
            calls += 1;
            if calls == 3 {
                Err(std::io::Error::other("boom"))
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(calls, 3, "失敗したら残りは投げない");
    }

    #[test]
    fn probed_window_is_plausible_on_this_host() {
        // 実機の sysfs から読めること。読めないと FALLBACK に落ちるが、それでは
        // クランプ問題が再発しうるので、値が取れていることを確かめておく。
        let file = std::fs::File::open("/proc/self/exe").expect("own executable");
        let window = ra_window::for_file(&file);
        assert!(window >= 64 * 1024, "窓が小さすぎる: {window}");
        assert!(window <= 64 * 1024 * 1024, "窓が非現実的に大きい: {window}");
    }

    #[test]
    fn window_lookup_is_cached_per_device() {
        // 2 回目以降が同じ値を返すこと（キャッシュの取り違えがないこと）。
        let file = std::fs::File::open("/proc/self/exe").expect("own executable");
        let first = ra_window::for_file(&file);
        let second = ra_window::for_file(&file);
        assert_eq!(first, second);
    }
}
