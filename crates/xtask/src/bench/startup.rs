//! Measures the cold-start I/O cost of real applications.
//!
//! It measures the difference between two conditions:
//!   - **cold**: launch as is, right after `drop_caches`.
//!   - **preheated**: after `drop_caches`, prefetch the executable and all its shared
//!     libraries, then launch.
//!
//! The preheated side is "the upper bound prefetching can gain in theory", not preload-ng's
//! prediction accuracy. How much of this upper bound the prediction actually captures is
//! answered separately by `bench accuracy`. Mixing the two makes it impossible to tell
//! whether the model or the prefetch mechanism is at fault.
//!
//! Launch completion is measured as "until the process exits". Targets are launched in a
//! mode that finishes immediately, such as `--version`, but even then the binary and all
//! its shared libraries are read in through page faults, so it is a reasonable proxy for
//! the cold-start I/O cost.
//!
//! # Some parts cannot be cooled
//!
//! Even right after `drop_caches`, libraries shared across the whole system, such as libc
//! and ld-linux, come back within microseconds. The measurement machinery itself (`sync`,
//! `sysctl`, `sudo`, this xtask) links them, so they are faulted back in the moment they
//! are dropped. In measurements, of the dependencies of `/usr/bin/ls` only the binary
//! itself was at 0%; libc stayed 92% resident and ld-linux 100%.
//!
//! This is not a flaw in the measurement but **a description of reality**. When `ls` is
//! launched on a running system, libc is always loaded, so prefetching cannot make `ls`
//! start faster. Therefore failing to cool is not treated as a failure; instead **each
//! trial measures how cold it actually got and reports it alongside the result**. A target
//! that did not cool should be read not as "prefetching has no effect" but as "prefetching
//! has nothing to do", and the cold column is shown so the two can be told apart.
//!
//! Meaningful differences show up for applications with large, exclusive dependencies
//! (browsers, IDEs, image processing).

use crate::cache;
use crate::prefetch_harness::{Corpus, build_prefetcher, shared_object_closure};
use crate::stats::Summary;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// A measurement target.
#[derive(Debug, Clone)]
pub struct Target {
    pub binary: PathBuf,
    /// Arguments that make it exit immediately.
    pub args: Vec<String>,
}

/// Looks for binaries that can be targets.
///
/// Those that do not accept `--version` are excluded. The caller must state the exclusions
/// in the report — dropping them silently makes it unclear what was measured.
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

/// Checks, while the cache is still warm, whether it exits successfully with `--version`.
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

/// Rule of thumb: with more than this resident, it cannot be called a "cold measurement".
///
/// The measurement continues even if it is exceeded (exceeding it is itself a finding). It
/// only needs to be distinguishable in the output; it is not a reason to stop.
const MEANINGFULLY_COLD: f64 = 0.50;

#[derive(Debug, Clone)]
pub struct TargetResult {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    /// How cold it actually got right after `drop_caches`. Shared libraries come back, so
    /// it does not reach 0.
    pub achieved_cold: Summary,
    pub cold_wall: Summary,
    pub cold_majflt: Summary,
    pub preheated_wall: Summary,
    pub preheated_majflt: Summary,
}

impl TargetResult {
    /// How many times faster preheating made it.
    pub fn speedup(&self) -> Option<f64> {
        self.cold_wall.speedup_over(&self.preheated_wall)
    }

    /// Whether the difference exceeds the noise.
    pub fn significant(&self) -> bool {
        self.cold_wall.differs_from(&self.preheated_wall)
    }

    /// Whether "launch from a cold state" was actually measured.
    pub fn was_cold(&self) -> bool {
        self.achieved_cold.median < MEANINGFULLY_COLD
    }

    /// How the result should be read.
    ///
    /// "Did not cool completely" is a separate axis from whether there is an effect. The
    /// part that did not cool makes the cold side look faster than it really is, so the
    /// speedup is **underestimated**. In measurements, `ls` still got 5.28x faster with 85%
    /// staying resident. That cannot be called "nothing to do", so it is shown separately
    /// from the effect verdict.
    pub fn verdict(&self) -> &'static str {
        let effect = if !self.significant() {
            "within noise"
        } else if self.preheated_wall.median < self.cold_wall.median {
            "faster"
        } else {
            "slower"
        };

        match (self.was_cold(), effect) {
            (true, effect) => effect,
            // If it did not cool completely, a true cold start should be even slower, so
            // the speedup shown here is a lower bound.
            (false, "faster") => "faster (lower bound)",
            (false, "within noise") => "within noise (partly warm)",
            (false, _) => "slower (partly warm)",
        }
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
        let mut achieved_cold = Vec::with_capacity(trials);

        for _ in 0..trials {
            // --- cold ---
            cache::drop_caches()?;
            // Not cooling completely is not a failure. Shared libraries such as libc are
            // faulted back in immediately by the measurement machinery itself, so it does
            // not reach 0. Measure how cold it got and report it alongside the result so
            // readers can judge.
            achieved_cold.push(cache::weighted_residency(&corpus.paths)?);
            let (wall, majflt) = time_run(target)?;
            cold_wall.push(wall);
            cold_majflt.push(majflt as f64);

            // --- preheated ---
            cache::drop_caches()?;
            let prefetcher = build_prefetcher("readahead", concurrency)?;
            let _ = corpus.prefetch_with(prefetcher.as_ref()).await;
            // Wait for asynchronous backends to finish reading before launching. Launching
            // without waiting mixes the prefetch effect with the app's own reads.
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
            achieved_cold: Summary::from_samples(&achieved_cold).expect("trials >= 1"),
            cold_wall: Summary::from_samples(&cold_wall).expect("trials >= 1"),
            cold_majflt: Summary::from_samples(&cold_majflt).expect("trials >= 1"),
            preheated_wall: Summary::from_samples(&preheated_wall).expect("trials >= 1"),
            preheated_majflt: Summary::from_samples(&preheated_majflt).expect("trials >= 1"),
        });
    }

    Ok(results)
}

/// Launches once and returns (wall seconds, major fault count).
///
/// The major fault count is recorded too because wall time is shaken by other processes'
/// I/O and scheduling, while major faults directly count "how many times it went to the
/// disk". If preheating works, the fault count reliably drops. Looking only at time, an
/// effect can be hidden by measurement noise.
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

/// Cumulative major faults of the child processes waited for so far.
fn children_majflt() -> i64 {
    use nix::sys::resource::{UsageWho, getrusage};
    getrusage(UsageWho::RUSAGE_CHILDREN)
        .map(|usage| usage.major_page_faults())
        .unwrap_or(0)
}

pub fn render(results: &[TargetResult]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<14} {:>5} {:>11} {:>9} {:>10} {:>10} {:>8} {:>9} {:>9}  {}\n",
        "target",
        "files",
        "bytes",
        "resident",
        "cold (ms)",
        "warm (ms)",
        "speedup",
        "cold flt",
        "warm flt",
        "verdict",
    ));
    out.push_str(&"-".repeat(118));
    out.push('\n');

    for r in results {
        let speedup = match r.speedup() {
            Some(value) => format!("{value:.2}x"),
            None => "n/a".to_string(),
        };
        out.push_str(&format!(
            "{:<14} {:>5} {:>11} {:>8.0}% {:>10.1} {:>10.1} {:>8} {:>9.0} {:>9.0}  {}\n",
            r.name,
            r.files,
            r.bytes,
            // How cold it actually got. Close to 100% means prefetching has nothing to do.
            r.achieved_cold.median * 100.0,
            r.cold_wall.median * 1000.0,
            r.preheated_wall.median * 1000.0,
            speedup,
            r.cold_majflt.median,
            r.preheated_majflt.median,
            r.verdict(),
        ));
    }

    if results.iter().any(|r| !r.was_cold()) {
        out.push_str(
            "\nThe `resident` column is how much of the closure was still cached when the \"cold\" \n\
             side was measured. libc and ld-linux cannot be evicted here: the measurement \n\
             machinery itself (sudo, sysctl, this harness) re-faults them within microseconds \n\
             of the drop. Where that fraction is high the cold timing is optimistic, so the \n\
             speedup shown is a lower bound on a genuinely cold start — hence \"lower bound\".\n",
        );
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
        result_with_residency(cold, warm, mad, 0.02)
    }

    fn result_with_residency(cold: f64, warm: f64, mad: f64, resident: f64) -> TargetResult {
        TargetResult {
            name: "test".into(),
            files: 10,
            bytes: 1024,
            achieved_cold: summary(resident, 0.0),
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
        // If preheating changes things only within the measurement error, it is not an
        // improvement.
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
    fn a_partly_warm_run_reports_its_speedup_as_a_lower_bound() {
        // In measurements, `ls` got 5.28x faster even with 85% staying resident. Not
        // cooling must not be read as "no effect". The part that did not cool makes the
        // cold side faster, so the true value is at least this.
        let r = result_with_residency(0.010, 0.002, 0.0005, 0.85);
        assert!(!r.was_cold());
        assert_eq!(r.verdict(), "faster (lower bound)");

        let table = render(std::slice::from_ref(&r));
        assert!(table.contains("lower bound"), "{table}");
        assert!(
            table.contains("re-faults them within microseconds"),
            "the reason is written in a readable form\n{table}"
        );
    }

    #[test]
    fn a_partly_warm_run_with_no_effect_is_still_marked_partly_warm() {
        let r = result_with_residency(0.010, 0.010, 0.002, 0.85);
        assert_eq!(r.verdict(), "within noise (partly warm)");
    }

    #[test]
    fn a_genuinely_cold_target_is_judged_on_its_timings() {
        let faster = result_with_residency(0.100, 0.025, 0.001, 0.03);
        assert!(faster.was_cold());
        assert_eq!(faster.verdict(), "faster");

        let noisy = result_with_residency(0.100, 0.098, 0.010, 0.03);
        assert_eq!(noisy.verdict(), "within noise");

        let regressed = result_with_residency(0.025, 0.100, 0.001, 0.03);
        assert_eq!(regressed.verdict(), "slower");
    }

    #[test]
    fn the_residency_note_is_omitted_when_every_target_was_cold() {
        let table = render(&[result_with_residency(0.1, 0.05, 0.001, 0.02)]);
        assert!(
            !table.contains("lower bound"),
            "the table is not filled with unneeded notes\n{table}"
        );
    }

    #[test]
    fn discovery_reports_what_it_skipped() {
        // Dropping them silently makes it unclear what was measured.
        let (targets, skipped) = discover(&["sh", "definitely-not-a-real-binary-xtask-test"]);
        assert!(
            skipped
                .iter()
                .any(|s| s.contains("definitely-not-a-real-binary")),
            "{skipped:?}"
        );
        // sh does not accept --version, so it should end up excluded. Either way, the
        // requirement is that it "does not silently disappear".
        let accounted = targets.len() + skipped.len();
        assert_eq!(
            accounted, 2,
            "every candidate appears as either accepted or excluded"
        );
    }

    #[test]
    fn discovery_finds_a_binary_that_accepts_version() {
        // coreutils ls has --version. In environments without it, it ends up skipped.
        let (targets, skipped) = discover(&["ls"]);
        assert_eq!(targets.len() + skipped.len(), 1);
        if let Some(target) = targets.first() {
            assert!(target.binary.is_absolute(), "{:?}", target.binary);
            assert_eq!(target.args, vec!["--version".to_string()]);
        }
    }

    #[test]
    fn major_fault_counter_is_monotonic() {
        // getrusage(RUSAGE_CHILDREN) is cumulative. It never decreases.
        let before = children_majflt();
        let _ = Command::new("/bin/true").status();
        let after = children_majflt();
        assert!(after >= before, "before={before} after={after}");
    }
}
