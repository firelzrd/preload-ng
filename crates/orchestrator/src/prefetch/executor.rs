#![deny(unsafe_code)]

//! 計画を実行する。
//!
//! 並行制御・`mincore` による絞り込み・レポートの組み立てをここに集約し、
//! 各バックエンドには syscall 本体（[`FetchStrategy`]）だけを残す。以前は
//! 「クロージャが自前で mincore するか」だけが違う実行器が 2 本あり、タスク展開・
//! 並行制御・集計が二重に書かれていた。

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

/// 1 つのマップを処理した結果。
struct MapOutcome {
    /// 実際に取りに行ったバイト数。
    fetched: u64,
    /// 計画上のバイト数。
    planned: u64,
}

#[async_trait]
impl<S: FetchStrategy> Prefetcher for ConcurrentPrefetcher<S> {
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport {
        let mut report = PrefetchReport::default();
        let tasks = plan_tasks(plan, stores);

        // `buffer_unordered` はループの外で 1 度だけ組む。
        //
        // 以前は `stream.by_ref().buffer_unordered(n).next().await` を while 条件に
        // 書いていたが、これは **反復ごとにアダプタを作り直す**。1 つ取り出した
        // 時点でアダプタが drop され、同時に走らせていた残りの future もそこで
        // 捨てられる。concurrency = 1 では 1 個ずつしか積まないので表面化せず、
        // 既定値が 1 だったために気づかれていなかった。2 以上にすると計画の
        // 大半が黙って実行されない。
        let mut stream = stream::iter(tasks)
            .map(|(map_id, map_key, path, offset, length)| {
                let strategy = Arc::clone(&self.strategy);
                // 実読みちをパス別に戻すには、パスを spawn_blocking の結果と一緒に
                // 返す必要がある。`Arc` のクローンなのでコストは無視できる。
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
                    // 実読みちはパス別にも覚える。同じファイルの別セグメントが
                    // 計画に入ることがあるので合算する。
                    if outcome.fetched > 0 {
                        let slot = report.fetched_per_path.entry(path).or_insert(0u64);
                        *slot = slot.saturating_add(outcome.fetched);
                    }
                    // 1 バイトも取りに行かなかった = 全ページ常駐。次の tick では
                    // 調べ直さない。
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

/// `O_NOATIME` を諦めたか。
///
/// `open(2)` は、実 UID がファイル所有者と一致せず `CAP_FOWNER` も持たない場合、
/// `O_NOATIME` を **EPERM** で拒む。これは**プロセスの性質**であってファイルごとの
/// 性質ではないので、1 度拒まれたら以降は要求しない。毎回 1 回目の open を
/// 捨てるのは無駄でしかない。
static NOATIME_REFUSED: AtomicBool = AtomicBool::new(false);

/// prefetch のためにファイルを開く。
///
/// `O_NOATIME` は atime の更新を避けるためのもので、何千ものファイルを温める
/// デーモンにとっては意味がある。ただし**所有していないファイルには使えない**。
///
/// 無条件に付けていたため、root 以外で走らせるとシステムのライブラリを 1 つも
/// 開けなかった（`/usr/lib/.../libc.so.6` も `/etc/ld.so.cache` も root 所有）。
/// 計画は立つが実行が全滅し、失敗は `debug!` にしか出ないので、
/// 「なぜか何も速くならない」以上のことが分からなかった。
fn open_for_prefetch(path: &Path) -> std::io::Result<File> {
    if !NOATIME_REFUSED.load(Ordering::Relaxed) {
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOATIME)
            .open(path)
        {
            Ok(file) => return Ok(file),
            Err(err) if err.raw_os_error() == Some(libc::EPERM) => {
                // 1 度だけ報告する。毎ファイル出すと数千行になる。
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

/// 1 つのマップを処理する。
///
/// ファイルはここで **1 回だけ** 開く。以前は `uncached_ranges` が 1 回開き、
/// 未常駐レンジごとに戦略側がもう一度開いていたので、レンジ N 本のファイルで
/// N+1 回 open していた。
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
        // 戦略が自前で常駐判定する（madvise）。範囲全体を渡し、戻り値の
        // バイト数を信じる。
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

/// `mincore(2)` でページキャッシュを問い合わせ、未常駐の連続範囲を返す。
///
/// `mincore` が使えない場合は範囲全体を返す（絞り込めないなら全部取りに行く）。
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

    /// 所有していないファイルでも prefetch のために開けること。
    ///
    /// 回帰テスト。`O_NOATIME` を無条件に付けていたため、非 root では
    /// `open(2)` が EPERM を返し、システムのライブラリを 1 つも開けなかった。
    /// `/usr/lib/.../libc.so.6` も `/etc/ld.so.cache` も root 所有なので、
    /// 実質すべての prefetch が失敗していた。
    ///
    /// root で走らせた場合は `CAP_FOWNER` があるので最初の試行が成功し、
    /// 迂回路は通らない。どちらの場合も「開ける」ことが要件なので、
    /// アサーションはそのまま成り立つ。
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
            "{} を開けない: {:?}。所有していないファイルを温められないなら \
             prefetch は成立しない",
            path.display(),
            file.err()
        );
    }

    /// 自分が所有するファイルは当然開ける。迂回路が全体を壊していないことの確認。
    #[test]
    fn a_file_we_own_can_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mine");
        std::fs::write(&path, b"hello").unwrap();
        assert!(open_for_prefetch(&path).is_ok());
    }

    fn nix_uid() -> u32 {
        // `std` に getuid が無いので、自分のファイルの所有者から引く。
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

    /// 呼び出しを記録する戦略。実行器の側の振る舞いだけを見る。
    #[derive(Debug)]
    struct RecordingStrategy {
        calls: Mutex<Vec<(i64, i64)>>,
        wants_ranges: bool,
        /// `fetch` が返すバイト数。`None` なら要求長をそのまま返す。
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
        // 長さ 0 を「全部載っている」と扱うと、常駐の記憶に入って永久に
        // 調べ直されなくなる。
        let (_dir, path) = temp_file(4096);
        let (stores, plan) = plan_for(&[(path.as_path(), 0)]);
        let prefetcher = ConcurrentPrefetcher::new(ReadStrategy, 1);

        let report = prefetcher.execute(&plan, &stores).await;
        assert_eq!(report.num_maps, 1);
        assert!(report.fully_resident.is_empty());
    }

    #[tokio::test]
    async fn a_fully_resident_file_is_recorded_and_costs_no_fetch() {
        // 書いた直後なのでページキャッシュに載っている。
        let (_dir, path) = temp_file(256 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 256 * 1024)]);
        let prefetcher = ConcurrentPrefetcher::new(ReadaheadStrategy, 1);

        let report = prefetcher.execute(&plan, &stores).await;
        assert_eq!(report.num_maps, 1);
        assert_eq!(report.fetched_bytes, 0, "取りに行くものがない");
        assert_eq!(report.skipped_cached_bytes, 256 * 1024);
        assert_eq!(report.fully_resident.len(), 1);
    }

    #[tokio::test]
    async fn both_range_modes_produce_the_same_report_shape() {
        // 戦略が自前で常駐判定するかどうかは実行器の外から見えないこと。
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
        // 常駐しているファイルなので未常駐レンジは 0 本 → 1 度も呼ばれない。
        let (_dir, path) = temp_file(64 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 64 * 1024)]);

        let strategy = RecordingStrategy::new(true);
        let prefetcher = ConcurrentPrefetcher::new(strategy, 1);
        let report = prefetcher.execute(&plan, &stores).await;

        assert_eq!(report.fetched_bytes, 0);
        assert_eq!(
            prefetcher.strategy.calls.lock().unwrap().len(),
            0,
            "常駐済みなら syscall を 1 回も出さない"
        );
    }

    #[tokio::test]
    async fn a_strategy_that_handles_its_own_ranges_gets_the_whole_span() {
        let (_dir, path) = temp_file(64 * 1024);
        let (stores, plan) = plan_for(&[(path.as_path(), 64 * 1024)]);

        let prefetcher = ConcurrentPrefetcher::new(RecordingStrategy::new(false), 1);
        let _ = prefetcher.execute(&plan, &stores).await;

        let calls = prefetcher.strategy.calls.lock().unwrap().clone();
        assert_eq!(calls, vec![(0, 64 * 1024)], "範囲全体で 1 回");
    }

    #[tokio::test]
    async fn every_map_is_processed_at_any_concurrency() {
        // 回帰テスト。`buffer_unordered` をループ条件の中で組むと、1 つ取り出す
        // たびにアダプタごと drop され、同時に走らせていた残りが黙って捨てられる。
        // concurrency = 1 では表面化しないので、必ず 2 以上でも確かめる。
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
                "concurrency={concurrency} で {} 件しか処理されていない",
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
        // 書いた直後で常駐しているので、advise すべき範囲は無い。
        assert_eq!(report.fetched_bytes, 0);
        assert_eq!(report.fully_resident.len(), 1);
    }
}
