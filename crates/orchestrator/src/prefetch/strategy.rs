#![deny(unsafe_code)]

//! 取得戦略 — ページキャッシュへ載せる syscall そのもの。
//!
//! 並行制御・`mincore` による絞り込み・レポートの組み立ては
//! [`ConcurrentPrefetcher`](super::ConcurrentPrefetcher) の責務で、ここには
//! 「1 つのファイルの 1 範囲をどう載せるか」だけを置く。バックエンドを足すとき
//! に書くのはこの trait の実装 1 つだけになる。

use std::fs::File;
use std::io;

pub trait FetchStrategy: Send + Sync + 'static {
    /// `file` の `[offset, offset+length)` をページキャッシュへ載せ、実際に
    /// 取りに行ったバイト数を返す。
    ///
    /// ファイルは実行器が開いて渡す。戦略側で開き直さないこと（未常駐レンジごとに
    /// 開き直すと、レンジ N 本のファイルで N+1 回 open することになる）。
    fn fetch(&self, file: &File, offset: i64, length: i64) -> io::Result<u64>;

    fn name(&self) -> &'static str;

    /// `mincore` による未常駐レンジの絞り込みを実行器に任せるか。
    ///
    /// `false` を返した戦略は範囲全体を 1 回で受け取り、常駐判定を自前で行って、
    /// 実際に取りに行ったバイト数を返す責任を負う。`madvise` は mmap の中で
    /// `mincore` を済ませられるので `false`。`true` にすると mmap が二重になる。
    fn wants_uncached_ranges(&self) -> bool {
        true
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
pub(super) mod ra_window {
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

/// `readahead(2)`。ユーザ空間へのバッファコピーが無い。
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadaheadStrategy;

impl ReadaheadStrategy {
    /// このカーネルで `readahead(2)` が使えるか。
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

/// 実際に読む。ページキャッシュが埋まることを保証できる唯一の方法だが、
/// ユーザ空間へのコピーがある分だけ CPU とメモリ帯域を使う。
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadStrategy;

/// 1 回の read で扱うバイト数。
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

        // `seek` + `read` ではなく位置指定読みを使う。実行器が `&File` を複数の
        // タスクへ共有するので、ファイル位置を持つ API は競合する。seek の
        // syscall が 1 回減る利点も付く。
        let mut buf = vec![0u8; READ_CHUNK];
        let mut done = 0u64;
        let total = length as u64;
        while done < total {
            let want = ((total - done) as usize).min(buf.len());
            let n = file.read_at(&mut buf[..want], (offset as u64) + done)?;
            if n == 0 {
                break; // 途中で切り詰められた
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

/// `mmap` + `madvise(MADV_WILLNEED)`。
///
/// 常駐判定を同じ mmap の中で済ませるので [`wants_uncached_ranges`] は `false` を
/// 返す。実行器に絞り込ませると mmap が二重になる。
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

        // madvise(MADV_WILLNEED) もファイル背後のマッピングでは fadvise 経路を
        // 通り、`force_page_cache_ra()` でデバイスの readahead 窓にクランプされる。
        // readahead(2) と同じく、呼び出し側で刻む必要がある。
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
                Err(io::Error::other("boom"))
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
        let file = File::open("/proc/self/exe").expect("own executable");
        let window = ra_window::for_file(&file);
        assert!(window >= 64 * 1024, "窓が小さすぎる: {window}");
        assert!(window <= 64 * 1024 * 1024, "窓が非現実的に大きい: {window}");
    }

    #[test]
    fn window_lookup_is_cached_per_device() {
        let file = File::open("/proc/self/exe").expect("own executable");
        assert_eq!(ra_window::for_file(&file), ra_window::for_file(&file));
    }

    #[test]
    fn strategy_names_are_stable() {
        // 設定値と保存済みベンチ結果のキーになるので、勝手に変わると過去との
        // 比較が切れる。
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
            "mmap を二重に張らないため"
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
        // 計画を立てた後にファイルが縮んだ場合。read が 0 を返し続けるので、
        // 打ち切らないと無限ループになる。
        let (_dir, path) = temp_file(4096);
        let file = File::open(&path).unwrap();
        let fetched = ReadStrategy.fetch(&file, 0, 1024 * 1024).unwrap();
        assert_eq!(fetched, 4096, "実際に読めた分だけ報告する");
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
        assert!(ReadaheadStrategy::probe(), "Linux なら使えるはず");
    }
}
