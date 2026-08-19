//! prefetch バックエンドの正当性検証。
//!
//! 「速いが実は埋まっていない」を検出するのが目的。`readahead(2)` は非同期の
//! ヒントなので、発行が速くてもページが載っているとは限らない。スループットだけ
//! 見て `auto` の第一候補を決めると、何もしていないバックエンドが勝ちうる。

use crate::cache;
use crate::prefetch_harness::{BENCHMARKED_BACKENDS, Corpus, backend_name, build_prefetcher};
use anyhow::{Result, bail};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// prefetch 後に要求する常駐率。
///
/// 100% を要求しないのは、`readahead(2)` が非同期で、発行直後には最後の数ページが
/// まだ届いていないことがあるため。それでも大半が載っていなければバックエンドと
/// して機能していない。
const RESIDENT_THRESHOLD: f64 = 0.90;

/// 非同期バックエンドの完了を待つ猶予。
const SETTLE: Duration = Duration::from_millis(500);

pub struct BackendResult {
    pub backend: &'static str,
    pub cold_residency: f64,
    pub warm_residency: f64,
    pub elapsed: Duration,
    pub failures: usize,
    pub passed: bool,
}

/// 各バックエンドについて「冷える → 温める → 載っている」を確認する。
pub async fn run(paths: &[PathBuf], concurrency: usize) -> Result<Vec<BackendResult>> {
    let corpus = Corpus::from_paths(paths)?;
    let mut results = Vec::new();

    for backend in BENCHMARKED_BACKENDS {
        cache::drop_caches()?;

        // ここを飛ばすと、drop_caches が効いていない環境で「常駐率 100%、合格」と
        // なり、検証がまるごと無意味になる。
        cache::assert_cold(&corpus.paths, cache::COLD_THRESHOLD)?;
        let cold_residency = cache::weighted_residency(&corpus.paths)?;

        let prefetcher = build_prefetcher(backend, concurrency);
        let started = Instant::now();
        let report = corpus.prefetch_with(prefetcher.as_ref()).await;
        let elapsed = started.elapsed();

        // 非同期バックエンドに読み終わる時間を与える。ここを待たずに測ると
        // readahead が不当に低く出る。
        std::thread::sleep(SETTLE);
        let warm_residency = cache::weighted_residency(&corpus.paths)?;

        results.push(BackendResult {
            backend: backend_name(backend),
            cold_residency,
            warm_residency,
            elapsed,
            failures: report.failures.len(),
            passed: warm_residency >= RESIDENT_THRESHOLD && report.failures.is_empty(),
        });
    }

    Ok(results)
}

pub fn render(results: &[BackendResult]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<12} {:>12} {:>12} {:>12} {:>9}  {}\n",
        "backend", "cold", "after", "issue time", "failures", "verdict"
    ));
    out.push_str(&"-".repeat(76));
    out.push('\n');
    for r in results {
        out.push_str(&format!(
            "{:<12} {:>11.1}% {:>11.1}% {:>10.1}ms {:>9}  {}\n",
            r.backend,
            r.cold_residency * 100.0,
            r.warm_residency * 100.0,
            r.elapsed.as_secs_f64() * 1000.0,
            r.failures,
            if r.passed { "pass" } else { "FAIL" },
        ));
    }
    out
}

/// 1 つでも落ちていれば失敗として返す。
pub fn verdict(results: &[BackendResult]) -> Result<()> {
    let failed: Vec<&str> = results
        .iter()
        .filter(|r| !r.passed)
        .map(|r| r.backend)
        .collect();
    if !failed.is_empty() {
        bail!(
            "these prefetch backends did not fill the page cache: {}\n\
             A backend that reports success without making pages resident is worse \
             than no prefetching at all: it spends the budget and delivers nothing.",
            failed.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(backend: &'static str, warm: f64, failures: usize) -> BackendResult {
        BackendResult {
            backend,
            cold_residency: 0.0,
            warm_residency: warm,
            elapsed: Duration::from_millis(10),
            failures,
            passed: warm >= RESIDENT_THRESHOLD && failures == 0,
        }
    }

    #[test]
    fn a_backend_that_fills_the_cache_passes() {
        let results = [result("readahead", 0.99, 0)];
        assert!(results[0].passed);
        assert!(verdict(&results).is_ok());
    }

    #[test]
    fn a_backend_that_leaves_pages_cold_fails() {
        // これが本検証の目的。発行が速くても載っていなければ役に立たない。
        let results = [result("readahead", 0.10, 0)];
        assert!(!results[0].passed);
        let err = verdict(&results).unwrap_err();
        assert!(format!("{err:#}").contains("readahead"), "{err:#}");
    }

    #[test]
    fn read_failures_fail_the_backend_even_when_resident() {
        let results = [result("read", 1.0, 3)];
        assert!(!results[0].passed, "失敗を報告しているのに合格にはしない");
    }

    #[test]
    fn verdict_lists_every_failing_backend() {
        let results = [
            result("readahead", 0.99, 0),
            result("madvise", 0.20, 0),
            result("read", 0.30, 0),
        ];
        let message = format!("{:#}", verdict(&results).unwrap_err());
        assert!(message.contains("madvise"), "{message}");
        assert!(message.contains("read"), "{message}");
        assert!(
            !message.contains("readahead,"),
            "合格したものは挙げない: {message}"
        );
    }

    #[test]
    fn render_marks_pass_and_fail() {
        let table = render(&[result("readahead", 0.99, 0), result("madvise", 0.1, 0)]);
        assert!(table.contains("pass"), "{table}");
        assert!(table.contains("FAIL"), "{table}");
        assert!(table.contains("99.0%"), "{table}");
    }
}
