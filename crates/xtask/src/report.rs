//! Storage format and comparison of benchmark results.
//!
//! Results always carry host information so that numbers from different machines are not
//! compared by mistake. Putting an NVMe result next to a spinning-disk result and concluding
//! "it got 10x slower" is an accident the record format should prevent.

use crate::stats::Summary;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Record of one benchmark run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub kind: String,
    /// ISO8601. The caller passes it, since the policy is not to use `Date::now`.
    pub timestamp: String,
    pub git_describe: String,
    pub host: HostInfo,
    pub metrics: BTreeMap<String, Summary>,
    /// Accompanying information that is not numeric (the chosen backend, excluded targets,
    /// etc.).
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub kernel: String,
    pub cpu_model: String,
    pub cpu_count: usize,
    pub mem_total_kb: u64,
    pub root_fs: String,
    /// Whether the device backing the root is a spinning disk. SSDs and HDDs differ by orders
    /// of magnitude.
    pub root_rotational: Option<bool>,
}

impl HostInfo {
    pub fn collect() -> Self {
        Self {
            kernel: read_trimmed("/proc/sys/kernel/osrelease").unwrap_or_else(|| "?".into()),
            cpu_model: cpu_model().unwrap_or_else(|| "?".into()),
            cpu_count: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0),
            mem_total_kb: mem_total_kb().unwrap_or(0),
            root_fs: root_fs_type().unwrap_or_else(|| "?".into()),
            root_rotational: root_rotational(),
        }
    }

    /// Whether comparing with the other is meaningful.
    ///
    /// A difference here changes the numbers by orders of magnitude, so the comparison itself
    /// is stopped.
    pub fn comparable_to(&self, other: &HostInfo) -> bool {
        self.kernel == other.kernel
            && self.cpu_model == other.cpu_model
            && self.root_fs == other.root_fs
            && self.root_rotational == other.root_rotational
    }
}

impl Report {
    pub fn save(&self, dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        let name = format!(
            "{}-{}-{}.json",
            self.timestamp.replace(':', ""),
            self.kind,
            self.git_describe
        );
        let path = dir.join(name);
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, json)
            .with_context(|| format!("failed to write {}", path.display()))?;
        Ok(path)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
    }
}

/// Difference between two records.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub rows: Vec<ComparisonRow>,
    /// Circumstances that get in the way of comparison (different hosts, a metric present in
    /// only one of them, etc.).
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ComparisonRow {
    pub metric: String,
    pub before: f64,
    pub after: f64,
    /// Relative change, `after / before - 1`. Negative means a decrease.
    pub delta_ratio: Option<f64>,
    /// Whether it exceeds the noise. Changes that do not are not reported as improvements.
    pub significant: bool,
}

/// Compares two records.
///
/// A metric present in only one of them is not dropped but reported as a warning. Dropping
/// it silently would make a change that removed a metric look like "no difference".
pub fn compare(before: &Report, after: &Report) -> Comparison {
    let mut warnings = Vec::new();

    if !before.host.comparable_to(&after.host) {
        warnings.push(format!(
            "hosts differ ({} / {} / {} vs {} / {} / {}); absolute numbers are not comparable",
            before.host.kernel,
            before.host.cpu_model,
            before.host.root_fs,
            after.host.kernel,
            after.host.cpu_model,
            after.host.root_fs,
        ));
    }

    if before.kind != after.kind {
        warnings.push(format!(
            "different benchmark kinds: {} vs {}",
            before.kind, after.kind
        ));
    }

    let mut rows = Vec::new();
    for (metric, before_summary) in &before.metrics {
        match after.metrics.get(metric) {
            Some(after_summary) => {
                let delta_ratio = if before_summary.median == 0.0 {
                    None
                } else {
                    Some(after_summary.median / before_summary.median - 1.0)
                };
                rows.push(ComparisonRow {
                    metric: metric.clone(),
                    before: before_summary.median,
                    after: after_summary.median,
                    delta_ratio,
                    significant: after_summary.differs_from(before_summary),
                });
            }
            None => warnings.push(format!("metric {metric:?} is missing from the newer run")),
        }
    }

    for metric in after.metrics.keys() {
        if !before.metrics.contains_key(metric) {
            warnings.push(format!("metric {metric:?} is new in the newer run"));
        }
    }

    Comparison { rows, warnings }
}

/// Renders a comparison as a human-readable table.
pub fn render_comparison(comparison: &Comparison) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<34} {:>14} {:>14} {:>10}  {}\n",
        "metric", "before", "after", "delta", "verdict"
    ));
    out.push_str(&"-".repeat(90));
    out.push('\n');

    for row in &comparison.rows {
        let delta = match row.delta_ratio {
            Some(ratio) => format!("{:+.1}%", ratio * 100.0),
            None => "n/a".to_string(),
        };
        // Do not call an insignificant difference an "improvement". When false positives
        // keep coming, nobody looks anymore.
        let verdict = if !row.significant {
            "within noise"
        } else if row.after < row.before {
            "lower"
        } else {
            "higher"
        };
        out.push_str(&format!(
            "{:<34} {:>14.4} {:>14.4} {:>10}  {}\n",
            row.metric, row.before, row.after, delta, verdict
        ));
    }

    if !comparison.warnings.is_empty() {
        out.push('\n');
        for warning in &comparison.warnings {
            out.push_str(&format!("warning: {warning}\n"));
        }
    }

    out
}

fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

fn cpu_model() -> Option<String> {
    let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    text.lines()
        .find(|line| line.starts_with("model name"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim().to_string())
}

fn mem_total_kb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    text.lines()
        .find(|line| line.starts_with("MemTotal:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
}

fn root_mount_source() -> Option<(String, String)> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    for line in text.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let mount_point = fields.get(4)?;
        if *mount_point != "/" {
            continue;
        }
        // After the mount options comes " - ", then fs_type, then source.
        let sep = fields.iter().position(|f| *f == "-")?;
        let fs_type = fields.get(sep + 1)?.to_string();
        let source = fields.get(sep + 2)?.to_string();
        return Some((fs_type, source));
    }
    None
}

fn root_fs_type() -> Option<String> {
    root_mount_source().map(|(fs_type, _)| fs_type)
}

/// Whether the block device backing the root is a spinning disk.
///
/// Derives the parent device name from a partition such as `/dev/nvme0n1p2` and reads
/// `/sys/block/<dev>/queue/rotational`. `None` if it cannot tell.
fn root_rotational() -> Option<bool> {
    let (_, source) = root_mount_source()?;
    let name = source.strip_prefix("/dev/")?;
    let parent = parent_block_device(name);
    let value = read_trimmed(&format!("/sys/block/{parent}/queue/rotational"))?;
    match value.as_str() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// Finds the parent block device name for a partition name.
///
/// Asks sysfs. The kernel creates `/sys/class/block/<name>/partition` only for partitions,
/// and places their real directory directly under the parent device's directory. In other
/// words the kernel holds the parent-child relation, and there is no need to guess it from
/// names.
///
/// Relying on guesses is a real problem because one set of rules is not enough. In `sda2`
/// the trailing digits are the partition number, but `nvme0n1`, `mmcblk0`, `loop0` and
/// `zram0` all have base names that end in a digit. Applying the same rule produces
/// nonexistent names such as `nvme0n` and `zram`, the read of `rotational` fails silently,
/// and the check of whether hosts are comparable becomes lax.
///
/// Falls back to [`parent_block_device_by_name`] only when sysfs cannot be read.
pub fn parent_block_device(name: &str) -> String {
    parent_block_device_via_sysfs(name).unwrap_or_else(|| parent_block_device_by_name(name))
}

fn parent_block_device_via_sysfs(name: &str) -> Option<String> {
    let real = std::fs::canonicalize(format!("/sys/class/block/{name}")).ok()?;
    // Only partitions have `partition`. Without it, this is the device itself.
    if !real.join("partition").exists() {
        return Some(name.to_string());
    }
    real.parent()?.file_name()?.to_str().map(String::from)
}

/// Name-based guess for when sysfs is unavailable.
///
/// Trailing digits are stripped as a partition number only for the `sd` / `vd` / `hd` /
/// `xvd` families. These four are a closed, known set, while other base names can end in a
/// digit, so this errs on the safe side compared with listing "base names that end in a
/// digit". Otherwise only a `p<N>` suffix is treated as a partition.
pub fn parent_block_device_by_name(name: &str) -> String {
    // A `p<N>` suffix. To avoid mistaking the `p` in `loop0`, it also checks that the
    // character before `p` is a digit (`loop0` in `loop0p1` ends in a digit, but `loo` in
    // `loop0` does not).
    if let Some(idx) = name.rfind('p') {
        let (head, rest) = name.split_at(idx);
        let tail = &rest[1..];
        if !tail.is_empty()
            && tail.chars().all(|c| c.is_ascii_digit())
            && head.ends_with(|c: char| c.is_ascii_digit())
        {
            return head.to_string();
        }
    }

    const TRAILING_DIGIT_FAMILIES: &[&str] = &["sd", "vd", "hd", "xvd"];
    if TRAILING_DIGIT_FAMILIES
        .iter()
        .any(|family| name.starts_with(family))
    {
        let trimmed = name.trim_end_matches(|c: char| c.is_ascii_digit());
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostInfo {
        HostInfo {
            kernel: "6.12.74".into(),
            cpu_model: "Test CPU".into(),
            cpu_count: 16,
            mem_total_kb: 32_000_000,
            root_fs: "ext4".into(),
            root_rotational: Some(false),
        }
    }

    fn report(kind: &str, metrics: &[(&str, f64, f64)]) -> Report {
        Report {
            kind: kind.into(),
            timestamp: "2026-08-19T00:00:00Z".into(),
            git_describe: "abc1234".into(),
            host: host(),
            metrics: metrics
                .iter()
                .map(|(name, median, mad)| {
                    (
                        (*name).to_string(),
                        Summary {
                            samples: 5,
                            median: *median,
                            mad: *mad,
                            min: *median - *mad,
                            max: *median + *mad,
                        },
                    )
                })
                .collect(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn name_heuristic_handles_nvme() {
        assert_eq!(parent_block_device_by_name("nvme0n1p2"), "nvme0n1");
        assert_eq!(
            parent_block_device_by_name("nvme0n1"),
            "nvme0n1",
            "the base name ends in a digit; stripping it gives a nonexistent name"
        );
    }

    #[test]
    fn name_heuristic_handles_trailing_digit_families() {
        assert_eq!(parent_block_device_by_name("sda2"), "sda");
        assert_eq!(parent_block_device_by_name("sda"), "sda");
        assert_eq!(parent_block_device_by_name("vdb15"), "vdb");
        assert_eq!(parent_block_device_by_name("xvda1"), "xvda");
    }

    #[test]
    fn name_heuristic_handles_mmc() {
        assert_eq!(parent_block_device_by_name("mmcblk0p1"), "mmcblk0");
        assert_eq!(parent_block_device_by_name("mmcblk0"), "mmcblk0");
    }

    #[test]
    fn name_heuristic_leaves_digit_suffixed_whole_devices_alone() {
        // Mistaking the `p` in `loop0` for a suffix gives `loo`. zram likewise has a base
        // name that ends in a digit.
        assert_eq!(parent_block_device_by_name("loop0"), "loop0");
        assert_eq!(parent_block_device_by_name("loop10"), "loop10");
        assert_eq!(parent_block_device_by_name("loop0p1"), "loop0");
        assert_eq!(parent_block_device_by_name("zram0"), "zram0");
        assert_eq!(parent_block_device_by_name("md127"), "md127");
        assert_eq!(parent_block_device_by_name("dm-0"), "dm-0");
    }

    #[test]
    fn every_block_device_resolves_to_an_existing_parent() {
        // Final check that the rules are right: for every block device that exists on this
        // host, the result must exist. Looking up a nonexistent name silently turns the
        // rotational check into None, and the check of whether hosts are comparable becomes
        // lax.
        let Ok(entries) = std::fs::read_dir("/sys/class/block") else {
            return; // this check does not apply in an environment without /sys
        };
        let mut checked = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let parent = parent_block_device(&name);
            assert!(
                std::path::Path::new(&format!("/sys/class/block/{parent}")).exists(),
                "{name} -> {parent} does not exist in /sys/class/block"
            );
            checked += 1;
        }
        assert!(checked > 0, "no block devices found at all");
    }

    #[test]
    fn host_info_collects_something_real() {
        // Assumes it runs on Linux. A field left as "?" means reading it is broken.
        let info = HostInfo::collect();
        assert_ne!(info.kernel, "?", "kernel version was not read");
        assert!(info.cpu_count > 0);
        assert!(info.mem_total_kb > 0, "MemTotal was not read");
        assert_ne!(info.root_fs, "?", "root fs type was not read");
    }

    #[test]
    fn a_change_within_noise_is_reported_as_such() {
        let before = report("startup", &[("wall_secs", 1.00, 0.10)]);
        let after = report("startup", &[("wall_secs", 1.05, 0.10)]);

        let cmp = compare(&before, &after);
        assert_eq!(cmp.rows.len(), 1);
        assert!(!cmp.rows[0].significant, "0.05 < 0.10+0.10");
        assert!(render_comparison(&cmp).contains("within noise"));
    }

    #[test]
    fn a_real_improvement_is_reported_as_lower() {
        let before = report("startup", &[("wall_secs", 1.00, 0.01)]);
        let after = report("startup", &[("wall_secs", 0.40, 0.01)]);

        let cmp = compare(&before, &after);
        assert!(cmp.rows[0].significant);
        let delta = cmp.rows[0].delta_ratio.unwrap();
        assert!((delta - (-0.6)).abs() < 1e-9, "delta = {delta}");
        assert!(render_comparison(&cmp).contains("lower"));
    }

    #[test]
    fn different_hosts_produce_a_warning() {
        // Do not invite judgments that put an NVMe result next to a spinning-disk result.
        let before = report("startup", &[("wall_secs", 1.0, 0.1)]);
        let mut after = report("startup", &[("wall_secs", 1.0, 0.1)]);
        after.host.root_rotational = Some(true);

        let cmp = compare(&before, &after);
        assert!(
            cmp.warnings.iter().any(|w| w.contains("hosts differ")),
            "{:?}",
            cmp.warnings
        );
    }

    #[test]
    fn a_removed_metric_is_not_silently_dropped() {
        // Dropping it silently would make a change that removed a metric look like "no
        // difference".
        let before = report(
            "startup",
            &[("wall_secs", 1.0, 0.1), ("majflt", 100.0, 5.0)],
        );
        let after = report("startup", &[("wall_secs", 1.0, 0.1)]);

        let cmp = compare(&before, &after);
        assert!(
            cmp.warnings
                .iter()
                .any(|w| w.contains("majflt") && w.contains("missing")),
            "{:?}",
            cmp.warnings
        );
    }

    #[test]
    fn a_new_metric_is_announced() {
        let before = report("startup", &[("wall_secs", 1.0, 0.1)]);
        let after = report(
            "startup",
            &[("wall_secs", 1.0, 0.1), ("majflt", 100.0, 5.0)],
        );

        let cmp = compare(&before, &after);
        assert!(
            cmp.warnings
                .iter()
                .any(|w| w.contains("majflt") && w.contains("new")),
            "{:?}",
            cmp.warnings
        );
    }

    #[test]
    fn mismatched_kinds_are_flagged() {
        let before = report("startup", &[("wall_secs", 1.0, 0.1)]);
        let after = report("backends", &[("wall_secs", 1.0, 0.1)]);
        let cmp = compare(&before, &after);
        assert!(
            cmp.warnings
                .iter()
                .any(|w| w.contains("different benchmark kinds"))
        );
    }

    #[test]
    fn report_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let original = report("startup", &[("wall_secs", 1.0, 0.1)]);
        let path = original.save(dir.path()).unwrap();

        let loaded = Report::load(&path).unwrap();
        assert_eq!(loaded.kind, original.kind);
        assert_eq!(loaded.metrics, original.metrics);
        assert_eq!(loaded.host.kernel, original.host.kernel);
    }

    #[test]
    fn saved_filename_has_no_colons() {
        // Some environments handle the `:` of ISO8601 poorly in file names.
        let dir = tempfile::tempdir().unwrap();
        let path = report("startup", &[]).save(dir.path()).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(!name.contains(':'), "{name}");
        assert!(name.contains("startup"), "{name}");
        assert!(name.contains("abc1234"), "{name}");
    }
}
