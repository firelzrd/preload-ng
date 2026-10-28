//! Scaffolding for calling the orchestrator's real prefetchers from the benchmarks.
//!
//! Writing a separate implementation for benchmarking would mean measuring something other
//! than the product code. This builds `Stores` and a `PrefetchPlan` and runs the
//! [`Prefetcher`] implementations of `crates/orchestrator` as they are.

use anyhow::{Result, bail};
use orchestrator::domain::MapSegment;
use orchestrator::prefetch::{PrefetchPlan, PrefetchRegistry, PrefetchReport, Prefetcher};
use orchestrator::stores::Stores;
use std::path::{Path, PathBuf};

/// Names of the backends to benchmark. `auto` is left out because it "picks one of them".
///
/// They are listed explicitly instead of taken from the registry so that the keys of the
/// benchmark results do not change with the environment. To measure a third-party backend,
/// name it with `--backend` (not implemented).
pub const BENCHMARKED_BACKENDS: &[&str] = &["readahead", "madvise", "read"];

/// Builds a prefetcher from its name. It uses the built-in registry as is, so the benchmarks
/// measure the same selection path as the product.
pub fn build_prefetcher(
    backend: &str,
    concurrency: usize,
) -> Result<Box<dyn Prefetcher + Send + Sync>> {
    PrefetchRegistry::with_builtins()
        .build(backend, concurrency)
        .map_err(Into::into)
}

/// Builds a plan that "warms everything" from a list of files.
#[derive(Debug)]
pub struct Corpus {
    pub stores: Stores,
    pub plan: PrefetchPlan,
    pub paths: Vec<PathBuf>,
    pub total_bytes: u64,
}

impl Corpus {
    pub fn from_paths(paths: &[PathBuf]) -> Result<Self> {
        let mut stores = Stores::default();
        let mut ids = Vec::new();
        let mut kept = Vec::new();
        let mut total_bytes = 0u64;

        for path in paths {
            let Ok(meta) = std::fs::metadata(path) else {
                continue;
            };
            if !meta.is_file() || meta.len() == 0 {
                continue;
            }
            let id = stores.ensure_map(MapSegment::new(path.clone(), 0, meta.len(), 0));
            ids.push(id);
            kept.push(path.clone());
            total_bytes = total_bytes.saturating_add(meta.len());
        }

        if ids.is_empty() {
            bail!("no readable, non-empty files in the corpus");
        }

        Ok(Self {
            plan: PrefetchPlan {
                maps: ids,
                total_bytes,
                // The budget is assumed to be used up. The planner is bypassed and the
                // given set is warmed as is.
                budget_bytes: total_bytes,
                skipped_resident: Vec::new(),
                // The harness measures the backends on a fixed set; it must not stop early.
                memory_policy: None,
                // Nor reorder it: the backends are compared on the same reads in the same order.
                sort: config::SortStrategy::None,
                segment_cap: 0,
            },
            stores,
            paths: kept,
            total_bytes,
        })
    }

    pub async fn prefetch_with(&self, prefetcher: &dyn Prefetcher) -> PrefetchReport {
        prefetcher.execute(&self.plan, &self.stores).await
    }
}

/// Lists the shared libraries an executable needs.
///
/// Picks `=> /path` from the output of `ldd` and adds the executable itself. This is "the
/// set of files a cold start is sure to read", used to measure the upper bound of what
/// prefetching can gain in theory. How much of it preload-ng's prediction gets right is
/// answered by a separate metric (`bench accuracy`).
pub fn shared_object_closure(binary: &Path) -> Result<Vec<PathBuf>> {
    let output = std::process::Command::new("ldd").arg(binary).output()?;
    if !output.status.success() {
        // ldd fails on statically linked binaries. Even then, the binary itself is warmed.
        return Ok(vec![binary.to_path_buf()]);
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut paths = vec![binary.to_path_buf()];
    for line in text.lines() {
        if let Some(path) = parse_ldd_line(line) {
            paths.push(path);
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Extracts the absolute path from one line of `ldd` output.
///
/// Accepted forms:
///   `        libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f...)`
///   `        /lib64/ld-linux-x86-64.so.2 (0x00007f...)`
/// Rejected forms:
///   `        linux-vdso.so.1 (0x00007ffd...)`   <- no real file
///   `        libfoo.so => not found`
pub fn parse_ldd_line(line: &str) -> Option<PathBuf> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }

    let candidate = match line.split_once("=>") {
        Some((_, rhs)) => rhs.trim(),
        // A line without `=>` counts only when it is a bare absolute path, as with the
        // dynamic linker itself.
        None => line,
    };

    let candidate = candidate.split(" (0x").next()?.trim();
    if candidate.is_empty() || candidate == "not found" {
        return None;
    }
    if !candidate.starts_with('/') {
        // Pseudo-objects such as the vdso do not exist as files.
        return None;
    }
    Some(PathBuf::from(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ldd_resolved_dependency_is_parsed() {
        let line = "        libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f2b8a000000)";
        assert_eq!(
            parse_ldd_line(line),
            Some(PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"))
        );
    }

    #[test]
    fn ldd_bare_absolute_path_is_parsed() {
        let line = "        /lib64/ld-linux-x86-64.so.2 (0x00007f2b8a2c1000)";
        assert_eq!(
            parse_ldd_line(line),
            Some(PathBuf::from("/lib64/ld-linux-x86-64.so.2"))
        );
    }

    #[test]
    fn vdso_has_no_file_and_is_skipped() {
        // They cannot be warmed because they do not exist. Including them would skew the
        // residency calculation.
        assert_eq!(
            parse_ldd_line("        linux-vdso.so.1 (0x00007ffd1e5f8000)"),
            None
        );
    }

    #[test]
    fn missing_dependency_is_skipped() {
        assert_eq!(parse_ldd_line("        libfoo.so.1 => not found"), None);
    }

    #[test]
    fn blank_and_statically_linked_notes_are_skipped() {
        assert_eq!(parse_ldd_line(""), None);
        assert_eq!(parse_ldd_line("        statically linked"), None);
        assert_eq!(parse_ldd_line("        not a dynamic executable"), None);
    }

    #[test]
    fn closure_of_a_real_binary_includes_itself_and_libc() {
        // /bin/sh always exists and is dynamically linked.
        let closure = shared_object_closure(Path::new("/bin/sh")).unwrap();
        assert!(
            closure.contains(&PathBuf::from("/bin/sh")),
            "includes the binary itself: {closure:?}"
        );
        assert!(
            closure
                .iter()
                .any(|p| p.to_string_lossy().contains("libc.so")),
            "includes libc: {closure:?}"
        );
        assert!(
            closure.iter().all(|p| p.is_absolute()),
            "absolute paths only: {closure:?}"
        );
    }

    #[test]
    fn corpus_skips_missing_and_empty_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.bin");
        std::fs::write(&real, vec![0u8; 8192]).unwrap();
        let empty = dir.path().join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        let missing = dir.path().join("missing.bin");

        let corpus = Corpus::from_paths(&[real.clone(), empty, missing]).unwrap();
        assert_eq!(corpus.paths, vec![real]);
        assert_eq!(corpus.total_bytes, 8192);
        assert_eq!(corpus.plan.maps.len(), 1);
    }

    #[test]
    fn empty_corpus_is_an_error_not_a_silent_success() {
        // Do not let zero targets be reported as "residency 100%, success".
        let dir = tempfile::tempdir().unwrap();
        let err = Corpus::from_paths(&[dir.path().join("nope")]).unwrap_err();
        assert!(format!("{err:#}").contains("no readable"), "{err:#}");
    }

    #[test]
    fn benchmarked_backends_all_resolve() {
        // The names used as benchmark keys must actually resolve in the registry.
        // If a name changes, results can no longer be compared with past ones.
        for name in BENCHMARKED_BACKENDS {
            let prefetcher = build_prefetcher(name, 1)
                .unwrap_or_else(|err| panic!("{name} does not resolve: {err}"));
            assert_eq!(&prefetcher.name(), name);
        }
    }

    #[test]
    fn auto_is_not_a_benchmark_target() {
        // `auto` "picks one of them", so measuring it by itself is meaningless.
        assert!(!BENCHMARKED_BACKENDS.contains(&"auto"));
    }
}
