//! ベンチ結果の保存形式と比較。
//!
//! 結果にホスト情報を必ず添えるのは、別マシンの数値を誤って比較しないため。
//! NVMe の結果と回転体の結果を並べて「10 倍遅くなった」と判断するのは、
//! 記録形式の側で防ぐべき事故。

use crate::stats::Summary;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 1 回のベンチ実行の記録。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub kind: String,
    /// ISO8601。`Date::now` を使わない方針のため呼び出し側が渡す。
    pub timestamp: String,
    pub git_describe: String,
    pub host: HostInfo,
    pub metrics: BTreeMap<String, Summary>,
    /// 数値にならない付随情報（選ばれたバックエンド、除外した対象など）。
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub kernel: String,
    pub cpu_model: String,
    pub cpu_count: usize,
    pub mem_total_kb: u64,
    pub root_fs: String,
    /// ルートを支えるデバイスが回転体か。SSD と HDD では桁が変わる。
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

    /// 比較しても意味がある相手かどうか。
    ///
    /// ここが違うと数値の桁が変わるので、比較そのものを止める。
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

/// 2 つの記録の差分。
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub rows: Vec<ComparisonRow>,
    /// 比較を妨げる事情（ホストが違う、片方にしかない指標がある等）。
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ComparisonRow {
    pub metric: String,
    pub before: f64,
    pub after: f64,
    /// 相対変化。`after / before - 1`。負なら減少。
    pub delta_ratio: Option<f64>,
    /// ノイズ幅を超えているか。超えないものを改善として報告しない。
    pub significant: bool,
}

/// 2 つの記録を比較する。
///
/// 片方にしかない指標は落とさず警告に出す。黙って落とすと、指標を消した変更が
/// 「差分なし」に見える。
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

/// 比較結果を人が読む表にする。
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
        // 有意でない差を「改善」と書かない。誤検知が続くと誰も見なくなる。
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
        // マウントオプションの後ろに " - " があり、その次が fs_type、その次が source。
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

/// ルートを支えるブロックデバイスが回転体か。
///
/// `/dev/nvme0n1p2` のようなパーティションから親デバイス名を作り、
/// `/sys/block/<dev>/queue/rotational` を読む。判定できなければ `None`。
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

/// パーティション名から親ブロックデバイス名を求める。
///
/// sysfs に問い合わせる。カーネルはパーティションにだけ
/// `/sys/class/block/<name>/partition` を作り、その実体は親デバイスのディレクトリ
/// 直下に置く。つまり親子関係はカーネルが持っており、名前から推測する必要はない。
///
/// 推測に頼ると規則が 1 系統では済まないことが実際に問題になる。`sda2` は末尾の
/// 数字がパーティション番号だが、`nvme0n1`・`mmcblk0`・`loop0`・`zram0` はいずれも
/// 本体名が数字で終わる。同じ規則を当てると `nvme0n` や `zram` という実在しない
/// 名前になり、`rotational` の読み取りが黙って失敗して、ホストの比較可否判定が
/// 甘くなる。
///
/// sysfs が読めないときだけ [`parent_block_device_by_name`] に落ちる。
pub fn parent_block_device(name: &str) -> String {
    parent_block_device_via_sysfs(name).unwrap_or_else(|| parent_block_device_by_name(name))
}

fn parent_block_device_via_sysfs(name: &str) -> Option<String> {
    let real = std::fs::canonicalize(format!("/sys/class/block/{name}")).ok()?;
    // `partition` があるのはパーティションだけ。無ければこれ自体がデバイス本体。
    if !real.join("partition").exists() {
        return Some(name.to_string());
    }
    real.parent()?.file_name()?.to_str().map(String::from)
}

/// sysfs が使えないときの名前ベースの推測。
///
/// 末尾の数字をパーティション番号として落とすのは `sd` / `vd` / `hd` / `xvd` の
/// 系統だけ。この 4 つは閉じた既知の集合で、他は本体名が数字で終わりうるため、
/// 「数字で終わる本体名」を列挙するより安全側に倒れる。それ以外は `p<N>` 接尾辞
/// だけをパーティションとみなす。
pub fn parent_block_device_by_name(name: &str) -> String {
    // `p<N>` 接尾辞。`loop0` の `p` を誤って拾わないよう、`p` の直前が数字で
    // あることまで確かめる（`loop0p1` の `loop0` は数字で終わるが、`loop0` の
    // `loo` は終わらない）。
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
            "本体名が数字で終わる。末尾を削ると実在しない名前になる"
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
        // `loop0` の `p` を接尾辞と誤認すると `loo` になる。zram も同様に
        // 本体名が数字で終わる。
        assert_eq!(parent_block_device_by_name("loop0"), "loop0");
        assert_eq!(parent_block_device_by_name("loop10"), "loop10");
        assert_eq!(parent_block_device_by_name("loop0p1"), "loop0");
        assert_eq!(parent_block_device_by_name("zram0"), "zram0");
        assert_eq!(parent_block_device_by_name("md127"), "md127");
        assert_eq!(parent_block_device_by_name("dm-0"), "dm-0");
    }

    #[test]
    fn every_block_device_resolves_to_an_existing_parent() {
        // 規則の正しさの最終確認: このホストに実在する全ブロックデバイスについて、
        // 変換先が実在すること。存在しない名前を引くと rotational の判定が黙って
        // None になり、ホストの比較可否判定が甘くなる。
        let Ok(entries) = std::fs::read_dir("/sys/class/block") else {
            return; // /sys が無い環境ではこの検査は成立しない
        };
        let mut checked = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let parent = parent_block_device(&name);
            assert!(
                std::path::Path::new(&format!("/sys/class/block/{parent}")).exists(),
                "{name} -> {parent} は /sys/class/block に存在しない"
            );
            checked += 1;
        }
        assert!(checked > 0, "ブロックデバイスが 1 つも見つからない");
    }

    #[test]
    fn host_info_collects_something_real() {
        // Linux 上で走る前提。フィールドが "?" のままなら読み取りが壊れている。
        let info = HostInfo::collect();
        assert_ne!(info.kernel, "?", "カーネル版が読めていない");
        assert!(info.cpu_count > 0);
        assert!(info.mem_total_kb > 0, "MemTotal が読めていない");
        assert_ne!(info.root_fs, "?", "ルートの fs 種別が読めていない");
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
        // NVMe の結果と回転体の結果を並べて判断させない。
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
        // 黙って落とすと、指標を消した変更が「差分なし」に見える。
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
        // ISO8601 の `:` はファイル名として扱いにくい環境がある。
        let dir = tempfile::tempdir().unwrap();
        let path = report("startup", &[]).save(dir.path()).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(!name.contains(':'), "{name}");
        assert!(name.contains("startup"), "{name}");
        assert!(name.contains("abc1234"), "{name}");
    }
}
