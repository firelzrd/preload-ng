//! prefetch バックエンドの性能比較。
//!
//! スループットだけで勝者を決めてはいけない。`readahead(2)` は非同期のヒントで、
//! 発行だけなら一瞬で終わる。常駐率を併記しないと「何もしていないバックエンド」が
//! 最速として選ばれる。`main.rs` の `auto` は現状 readahead を無条件に第一候補に
//! しているので、その妥当性をここで検証する。

use crate::cache;
use crate::prefetch_harness::{BENCHMARKED_BACKENDS, Corpus, backend_name, build_prefetcher};
use crate::stats::Summary;
use anyhow::Result;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SETTLE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct BackendMeasurement {
    pub backend: &'static str,
    /// 発行に掛かった時間（非同期バックエンドでは読み込み完了を含まない）。
    pub issue_secs: Summary,
    /// 発行 + 完了待ちのあとの常駐率。
    pub residency: Summary,
    /// プロセスの CPU 時間（user + sys）。
    pub cpu_secs: Summary,
    /// 常駐したバイト数を発行時間で割った見かけのスループット。
    pub issue_mbps: Summary,
}

impl BackendMeasurement {
    /// この結果を `auto` の候補として信用してよいか。
    ///
    /// 速くても埋まっていなければ候補にしない。
    pub fn trustworthy(&self) -> bool {
        self.residency.median >= 0.90
    }
}

pub async fn run(
    paths: &[PathBuf],
    trials: usize,
    concurrency: usize,
) -> Result<Vec<BackendMeasurement>> {
    let corpus = Corpus::from_paths(paths)?;
    let mut measurements = Vec::new();

    for backend in BENCHMARKED_BACKENDS {
        let mut issue = Vec::with_capacity(trials);
        let mut residency = Vec::with_capacity(trials);
        let mut cpu = Vec::with_capacity(trials);
        let mut mbps = Vec::with_capacity(trials);

        for _ in 0..trials {
            cache::drop_caches()?;
            cache::assert_cold(&corpus.paths, cache::COLD_THRESHOLD)?;

            let prefetcher = build_prefetcher(backend, concurrency);
            let cpu_before = self_cpu_secs();
            let started = Instant::now();
            let _ = corpus.prefetch_with(prefetcher.as_ref()).await;
            let elapsed = started.elapsed().as_secs_f64();
            let cpu_after = self_cpu_secs();

            std::thread::sleep(SETTLE);
            let resident = cache::weighted_residency(&corpus.paths)?;

            issue.push(elapsed);
            residency.push(resident);
            cpu.push((cpu_after - cpu_before).max(0.0));
            mbps.push(if elapsed > 0.0 {
                (corpus.total_bytes as f64 * resident) / elapsed / (1024.0 * 1024.0)
            } else {
                0.0
            });
        }

        measurements.push(BackendMeasurement {
            backend: backend_name(backend),
            issue_secs: Summary::from_samples(&issue).expect("trials >= 1"),
            residency: Summary::from_samples(&residency).expect("trials >= 1"),
            cpu_secs: Summary::from_samples(&cpu).expect("trials >= 1"),
            issue_mbps: Summary::from_samples(&mbps).expect("trials >= 1"),
        });
    }

    Ok(measurements)
}

/// 自プロセスの CPU 時間（user + sys）。
fn self_cpu_secs() -> f64 {
    use nix::sys::resource::{UsageWho, getrusage};
    match getrusage(UsageWho::RUSAGE_SELF) {
        Ok(usage) => {
            let user = usage.user_time();
            let sys = usage.system_time();
            user.tv_sec() as f64
                + user.tv_usec() as f64 / 1e6
                + sys.tv_sec() as f64
                + sys.tv_usec() as f64 / 1e6
        }
        Err(_) => 0.0,
    }
}

/// 常駐率が信用できるものの中で、発行が最も速いバックエンド。
///
/// 常駐率で足切りしてから速さで選ぶ。順序が逆だと「何もしていない最速」が勝つ。
pub fn recommended(measurements: &[BackendMeasurement]) -> Option<&BackendMeasurement> {
    measurements
        .iter()
        .filter(|m| m.trustworthy())
        .min_by(|a, b| a.issue_secs.median.total_cmp(&b.issue_secs.median))
}

pub fn render(measurements: &[BackendMeasurement]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<12} {:>12} {:>11} {:>12} {:>12}  {}\n",
        "backend", "issue (ms)", "residency", "cpu (ms)", "MiB/s", "usable"
    ));
    out.push_str(&"-".repeat(76));
    out.push('\n');

    for m in measurements {
        out.push_str(&format!(
            "{:<12} {:>12.1} {:>10.1}% {:>12.1} {:>12.1}  {}\n",
            m.backend,
            m.issue_secs.median * 1000.0,
            m.residency.median * 100.0,
            m.cpu_secs.median * 1000.0,
            m.issue_mbps.median,
            // 速さだけで選ばせないための列。
            if m.trustworthy() {
                "yes"
            } else {
                "NO (cache not filled)"
            },
        ));
    }

    match recommended(measurements) {
        Some(best) => out.push_str(&format!(
            "\nfastest backend that actually fills the cache: {}\n",
            best.backend
        )),
        None => {
            out.push_str("\nno backend filled the page cache; `auto` has nothing safe to pick\n")
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(median: f64) -> Summary {
        Summary {
            samples: 3,
            median,
            mad: 0.0,
            min: median,
            max: median,
        }
    }

    fn measurement(backend: &'static str, issue: f64, residency: f64) -> BackendMeasurement {
        BackendMeasurement {
            backend,
            issue_secs: summary(issue),
            residency: summary(residency),
            cpu_secs: summary(0.01),
            issue_mbps: summary(100.0),
        }
    }

    #[test]
    fn a_backend_that_fills_the_cache_is_usable() {
        assert!(measurement("read", 1.0, 0.99).trustworthy());
    }

    #[test]
    fn a_backend_that_leaves_pages_cold_is_not_usable() {
        assert!(!measurement("readahead", 0.001, 0.05).trustworthy());
    }

    #[test]
    fn a_fast_backend_that_does_nothing_is_not_recommended() {
        // これが常駐率を併記する理由そのもの。発行 1ms でも中身が空なら選ばない。
        let measurements = [
            measurement("readahead", 0.001, 0.02),
            measurement("madvise", 0.500, 0.98),
            measurement("read", 0.900, 0.99),
        ];
        let best = recommended(&measurements).expect("madvise qualifies");
        assert_eq!(best.backend, "madvise", "常駐率で足切りしてから速さで選ぶ");
    }

    #[test]
    fn nothing_is_recommended_when_no_backend_works() {
        let measurements = [
            measurement("readahead", 0.001, 0.01),
            measurement("madvise", 0.002, 0.02),
        ];
        assert!(recommended(&measurements).is_none());
        assert!(render(&measurements).contains("nothing safe to pick"));
    }

    #[test]
    fn render_flags_untrustworthy_backends() {
        let table = render(&[
            measurement("readahead", 0.001, 0.02),
            measurement("read", 0.9, 0.99),
        ]);
        assert!(table.contains("NO (cache not filled)"), "{table}");
        assert!(
            table.contains("fastest backend that actually fills"),
            "{table}"
        );
    }

    #[test]
    fn self_cpu_time_advances() {
        let before = self_cpu_secs();
        // 少し CPU を使う。
        let mut acc = 0u64;
        for i in 0..2_000_000u64 {
            acc = acc.wrapping_add(i);
        }
        assert!(acc > 0);
        let after = self_cpu_secs();
        assert!(after >= before, "before={before} after={after}");
    }
}
