//! 実アプリのコールドスタート I/O コストを測る。
//!
//! 測るのは 2 条件の差:
//!   - **cold**: `drop_caches` 直後にそのまま起動する。
//!   - **preheated**: `drop_caches` 後、実行ファイルと全共有ライブラリを prefetch
//!     してから起動する。
//!
//! preheated 側は「prefetch が理屈上稼げる上限」であって、preload-ng の予測精度
//! ではない。予測がこの上限のどれだけを実際に captured できるかは `bench accuracy`
//! が別に答える。両者を混ぜると、モデルが悪いのか prefetch 機構が悪いのかが
//! 分からなくなる。
//!
//! 起動の完了は「プロセスが終了するまで」で測る。対象は `--version` のように
//! すぐ終わるモードで起動するが、それでも本体と全共有ライブラリはページフォルト
//! で読み込まれるので、コールドスタートの I/O コストの代理として妥当。

use crate::cache;
use crate::prefetch_harness::{Corpus, build_prefetcher, shared_object_closure};
use crate::stats::Summary;
use anyhow::{Context, Result, bail};
use config::PrefetchBackend;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// 計測対象。
#[derive(Debug, Clone)]
pub struct Target {
    pub binary: PathBuf,
    /// すぐ終了させるための引数。
    pub args: Vec<String>,
}

/// 対象になりうるバイナリを探す。
///
/// `--version` を受け付けないものは除外する。除外したことは呼び出し側が
/// レポートへ明記すること — 黙って落とすと、測った対象が分からなくなる。
pub fn discover(candidates: &[&str]) -> (Vec<Target>, Vec<String>) {
    let mut targets = Vec::new();
    let mut skipped = Vec::new();

    for name in candidates {
        let Some(path) = which(name) else {
            skipped.push(format!("{name}: not installed"));
            continue;
        };
        if !accepts_version_flag(&path) {
            skipped.push(format!("{name}: does not accept --version"));
            continue;
        }
        targets.push(Target {
            binary: path,
            args: vec!["--version".to_string()],
        });
    }

    (targets, skipped)
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// `--version` で正常終了するかを、キャッシュが温かいうちに確かめる。
fn accepts_version_flag(binary: &Path) -> bool {
    Command::new(binary)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct TargetResult {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    pub cold_wall: Summary,
    pub cold_majflt: Summary,
    pub preheated_wall: Summary,
    pub preheated_majflt: Summary,
}

impl TargetResult {
    /// 予熱によって何倍速くなったか。
    pub fn speedup(&self) -> Option<f64> {
        self.cold_wall.speedup_over(&self.preheated_wall)
    }

    /// 差がノイズを超えているか。
    pub fn significant(&self) -> bool {
        self.cold_wall.differs_from(&self.preheated_wall)
    }
}

pub async fn run(
    targets: &[Target],
    trials: usize,
    concurrency: usize,
) -> Result<Vec<TargetResult>> {
    if trials == 0 {
        bail!("trials must be at least 1");
    }

    let mut results = Vec::new();

    for target in targets {
        let closure = shared_object_closure(&target.binary).with_context(|| {
            format!(
                "failed to resolve libraries for {}",
                target.binary.display()
            )
        })?;
        let corpus = Corpus::from_paths(&closure)?;

        let mut cold_wall = Vec::with_capacity(trials);
        let mut cold_majflt = Vec::with_capacity(trials);
        let mut preheated_wall = Vec::with_capacity(trials);
        let mut preheated_majflt = Vec::with_capacity(trials);

        for _ in 0..trials {
            // --- cold ---
            cache::drop_caches()?;
            cache::assert_cold(&corpus.paths, cache::COLD_THRESHOLD)?;
            let (wall, majflt) = time_run(target)?;
            cold_wall.push(wall);
            cold_majflt.push(majflt as f64);

            // --- preheated ---
            cache::drop_caches()?;
            cache::assert_cold(&corpus.paths, cache::COLD_THRESHOLD)?;
            let prefetcher = build_prefetcher(&PrefetchBackend::Readahead, concurrency);
            let _ = corpus.prefetch_with(prefetcher.as_ref()).await;
            // 非同期バックエンドの読み込み完了を待ってから起動する。待たずに
            // 起動すると、prefetch の効果とアプリ自身の読み込みが混ざる。
            std::thread::sleep(std::time::Duration::from_millis(500));
            let (wall, majflt) = time_run(target)?;
            preheated_wall.push(wall);
            preheated_majflt.push(majflt as f64);
        }

        results.push(TargetResult {
            name: target
                .binary
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| target.binary.display().to_string()),
            files: corpus.paths.len(),
            bytes: corpus.total_bytes,
            cold_wall: Summary::from_samples(&cold_wall).expect("trials >= 1"),
            cold_majflt: Summary::from_samples(&cold_majflt).expect("trials >= 1"),
            preheated_wall: Summary::from_samples(&preheated_wall).expect("trials >= 1"),
            preheated_majflt: Summary::from_samples(&preheated_majflt).expect("trials >= 1"),
        });
    }

    Ok(results)
}

/// 1 回起動して (wall 秒, major fault 数) を返す。
///
/// major fault 数を併せて採るのは、wall time が他プロセスの I/O やスケジューリング
/// に揺さぶられるのに対し、major fault は「ディスクまで取りに行った回数」を直接
/// 数えるため。予熱が効いていれば fault 数は確実に減る。時間だけ見ていると、
/// 効いているのに測定ノイズで見えないことがある。
fn time_run(target: &Target) -> Result<(f64, i64)> {
    let before = children_majflt();

    let started = Instant::now();
    let status = Command::new(&target.binary)
        .args(&target.args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("failed to run {}", target.binary.display()))?;
    let elapsed = started.elapsed().as_secs_f64();

    if !status.success() {
        bail!(
            "{} exited with {status}; it was accepted during discovery, so something \
             changed between discovery and measurement",
            target.binary.display()
        );
    }

    let after = children_majflt();
    Ok((elapsed, (after - before).max(0)))
}

/// これまでに待ち終えた子プロセスの major fault 累計。
fn children_majflt() -> i64 {
    use nix::sys::resource::{UsageWho, getrusage};
    getrusage(UsageWho::RUSAGE_CHILDREN)
        .map(|usage| usage.major_page_faults())
        .unwrap_or(0)
}

pub fn render(results: &[TargetResult]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<16} {:>6} {:>10} {:>11} {:>11} {:>9} {:>11} {:>11}  {}\n",
        "target",
        "files",
        "bytes",
        "cold (ms)",
        "warm (ms)",
        "speedup",
        "cold flt",
        "warm flt",
        "verdict",
    ));
    out.push_str(&"-".repeat(112));
    out.push('\n');

    for r in results {
        let speedup = match r.speedup() {
            Some(value) => format!("{value:.2}x"),
            None => "n/a".to_string(),
        };
        out.push_str(&format!(
            "{:<16} {:>6} {:>10} {:>11.1} {:>11.1} {:>9} {:>11.0} {:>11.0}  {}\n",
            r.name,
            r.files,
            r.bytes,
            r.cold_wall.median * 1000.0,
            r.preheated_wall.median * 1000.0,
            speedup,
            r.cold_majflt.median,
            r.preheated_majflt.median,
            // ノイズを超えない差を「改善」と書かない。
            if r.significant() {
                "significant"
            } else {
                "within noise"
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(median: f64, mad: f64) -> Summary {
        Summary {
            samples: 5,
            median,
            mad,
            min: median - mad,
            max: median + mad,
        }
    }

    fn result(cold: f64, warm: f64, mad: f64) -> TargetResult {
        TargetResult {
            name: "test".into(),
            files: 10,
            bytes: 1024,
            cold_wall: summary(cold, mad),
            cold_majflt: summary(500.0, 10.0),
            preheated_wall: summary(warm, mad),
            preheated_majflt: summary(5.0, 1.0),
        }
    }

    #[test]
    fn speedup_is_cold_over_warm() {
        let r = result(0.100, 0.025, 0.001);
        assert_eq!(r.speedup(), Some(4.0));
        assert!(r.significant());
    }

    #[test]
    fn a_difference_inside_the_noise_band_is_not_significant() {
        // 予熱しても測定誤差の範囲でしか変わらないなら、改善とは言えない。
        let r = result(0.100, 0.098, 0.010);
        assert!(!r.significant());
        assert!(render(std::slice::from_ref(&r)).contains("within noise"));
    }

    #[test]
    fn zero_warm_time_yields_no_speedup_rather_than_infinity() {
        let r = result(0.100, 0.0, 0.001);
        assert_eq!(r.speedup(), None);
        assert!(render(std::slice::from_ref(&r)).contains("n/a"));
    }

    #[test]
    fn discovery_reports_what_it_skipped() {
        // 黙って落とすと、何を測ったのか分からなくなる。
        let (targets, skipped) = discover(&["sh", "definitely-not-a-real-binary-xtask-test"]);
        assert!(
            skipped
                .iter()
                .any(|s| s.contains("definitely-not-a-real-binary")),
            "{skipped:?}"
        );
        // sh は --version を受け付けないので除外側に回るはず。どちらに転んでも
        // 「黙って消えない」ことが要件。
        let accounted = targets.len() + skipped.len();
        assert_eq!(accounted, 2, "全候補が採用か除外のどちらかに現れる");
    }

    #[test]
    fn discovery_finds_a_binary_that_accepts_version() {
        // coreutils の ls は --version を持つ。無い環境では skip 側に回る。
        let (targets, skipped) = discover(&["ls"]);
        assert_eq!(targets.len() + skipped.len(), 1);
        if let Some(target) = targets.first() {
            assert!(target.binary.is_absolute(), "{:?}", target.binary);
            assert_eq!(target.args, vec!["--version".to_string()]);
        }
    }

    #[test]
    fn major_fault_counter_is_monotonic() {
        // getrusage(RUSAGE_CHILDREN) は累積値。減ることはない。
        let before = children_majflt();
        let _ = Command::new("/bin/true").status();
        let after = children_majflt();
        assert!(after >= before, "before={before} after={after}");
    }
}
