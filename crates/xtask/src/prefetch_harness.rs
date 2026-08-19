//! ベンチから orchestrator の本物の prefetcher を呼ぶための足場。
//!
//! ベンチ用に別実装を書くと、測っているのが製品コードではなくなる。ここでは
//! `Stores` と `PrefetchPlan` を組み立てて、`crates/orchestrator` の
//! [`Prefetcher`] 実装をそのまま実行する。

use anyhow::{Result, bail};
use config::PrefetchBackend;
use orchestrator::domain::MapSegment;
use orchestrator::prefetch::{
    ConcurrentPrefetcher, MadviseStrategy, PrefetchPlan, PrefetchReport, Prefetcher, ReadStrategy,
    ReadaheadStrategy,
};
use orchestrator::stores::Stores;
use std::path::{Path, PathBuf};

/// ベンチ対象のバックエンド一覧。`Auto` は「どれかを選ぶ」ものなので含めない。
pub const BENCHMARKED_BACKENDS: &[PrefetchBackend] = &[
    PrefetchBackend::Readahead,
    PrefetchBackend::Madvise,
    PrefetchBackend::Read,
];

pub fn backend_name(backend: &PrefetchBackend) -> &'static str {
    match backend {
        PrefetchBackend::Auto => "auto",
        PrefetchBackend::Readahead => "readahead",
        PrefetchBackend::Madvise => "madvise",
        PrefetchBackend::Read => "read",
    }
}

pub fn build_prefetcher(backend: &PrefetchBackend, concurrency: usize) -> Box<dyn Prefetcher> {
    match backend {
        PrefetchBackend::Readahead => {
            Box::new(ConcurrentPrefetcher::new(ReadaheadStrategy, concurrency))
        }
        PrefetchBackend::Madvise => {
            Box::new(ConcurrentPrefetcher::new(MadviseStrategy, concurrency))
        }
        // `Auto` は起動時にどれかを選ぶだけで、それ自体の実装はない。ベンチで
        // 名指しされたら read に落とすのではなく、選択の対象外だと明示する。
        PrefetchBackend::Read | PrefetchBackend::Auto => {
            Box::new(ConcurrentPrefetcher::new(ReadStrategy, concurrency))
        }
    }
}

/// ファイル一覧から「全部を温める」計画を作る。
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
                // 予算は使い切る前提。プランナは通さず、与えた集合をそのまま温める。
                budget_bytes: total_bytes,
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

/// 実行ファイルが必要とする共有ライブラリを列挙する。
///
/// `ldd` の出力から `=> /path` を拾い、実行ファイル自身も加える。これは
/// 「コールドスタートで確実に読まれるファイル集合」で、prefetch が理屈上
/// 稼げる上限を測るのに使う。preload-ng の予測がそのうちどれだけ当てられるかは
/// 別の指標（`bench accuracy`）が答える。
pub fn shared_object_closure(binary: &Path) -> Result<Vec<PathBuf>> {
    let output = std::process::Command::new("ldd").arg(binary).output()?;
    if !output.status.success() {
        // 静的リンクのバイナリでは ldd が失敗する。その場合も本体だけは温める。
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

/// `ldd` の 1 行から絶対パスを取り出す。
///
/// 拾う形:
///   `        libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f...)`
///   `        /lib64/ld-linux-x86-64.so.2 (0x00007f...)`
/// 拾わない形:
///   `        linux-vdso.so.1 (0x00007ffd...)`   ← 実ファイルがない
///   `        libfoo.so => not found`
pub fn parse_ldd_line(line: &str) -> Option<PathBuf> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }

    let candidate = match line.split_once("=>") {
        Some((_, rhs)) => rhs.trim(),
        // `=>` がない行は、動的リンカ本体のように絶対パスがそのまま並ぶ場合のみ。
        None => line,
    };

    let candidate = candidate.split(" (0x").next()?.trim();
    if candidate.is_empty() || candidate == "not found" {
        return None;
    }
    if !candidate.starts_with('/') {
        // vdso のような擬似オブジェクトはファイルとして存在しない。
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
        // 温めようとしても存在しない。集合に入れると residency 計算が歪む。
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
        // /bin/sh は必ず存在し、動的リンクされている。
        let closure = shared_object_closure(Path::new("/bin/sh")).unwrap();
        assert!(
            closure.contains(&PathBuf::from("/bin/sh")),
            "本体が含まれること: {closure:?}"
        );
        assert!(
            closure
                .iter()
                .any(|p| p.to_string_lossy().contains("libc.so")),
            "libc が含まれること: {closure:?}"
        );
        assert!(
            closure.iter().all(|p| p.is_absolute()),
            "絶対パスだけ: {closure:?}"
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
        // 対象 0 件で「常駐率 100%、成功」と報告させない。
        let dir = tempfile::tempdir().unwrap();
        let err = Corpus::from_paths(&[dir.path().join("nope")]).unwrap_err();
        assert!(format!("{err:#}").contains("no readable"), "{err:#}");
    }

    #[test]
    fn backend_names_are_stable() {
        // 保存したレポートのキーになるので、勝手に変わると過去との比較が切れる。
        assert_eq!(backend_name(&PrefetchBackend::Readahead), "readahead");
        assert_eq!(backend_name(&PrefetchBackend::Madvise), "madvise");
        assert_eq!(backend_name(&PrefetchBackend::Read), "read");
    }
}
