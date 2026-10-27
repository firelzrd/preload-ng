#![forbid(unsafe_code)]

//! prefetch バックエンドの名前解決。
//!
//! 設定の `prefetch_backend` は名前（文字列）で、ここが実装へ解決する。組み込みの
//! 3 つは最初から登録されており、[`PrefetchRegistry::register_strategy`] で
//! 登録したものも同列に並ぶ。静的な登録なので、第三者の実装を使うには、
//! そのクレートを依存に足し、レジストリを組み立てている `cli` の
//! `PrefetchRegistry::with_builtins()` の直後で登録する 1 行を加えてビルドし直す。
//!
//! # なぜ enum ではなく名前か
//!
//! 以前 `prefetch_backend` は `enum PrefetchBackend` で、値を増やすには config
//! クレートを編集する必要があった。第三者が追加できないだけでなく、`cli` の
//! `match` を直し忘れると黙って別のバックエンドが選ばれる。
//!
//! 名前にすると解析時の検証は失われるが、代わりに起動時に登録済みの名前を
//! 列挙したエラーを出せる。`prefetch_backend = "readhead"` と綴り間違えたときに
//! 「そんな値はない」ではなく「使えるのは auto, madvise, read, readahead」と
//! 言えるほうが役に立つ。

use crate::prefetch::strategy::{FetchStrategy, MadviseStrategy, ReadStrategy, ReadaheadStrategy};
use crate::prefetch::{ConcurrentPrefetcher, Prefetcher};
use std::collections::BTreeMap;
use tracing::debug;

/// 設定でこの名前を指定すると、使えるものの中から自動で選ぶ。
pub const AUTO: &str = "auto";

type Factory = Box<dyn Fn(usize) -> Box<dyn Prefetcher + Send + Sync> + Send + Sync>;

struct Entry {
    factory: Factory,
    /// この環境で使えるか。
    probe: fn() -> bool,
    /// [`AUTO`] での優先順位。小さいほど先に試す。`None` は自動選択の対象外。
    auto_rank: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("unknown prefetch backend {name:?}; available: {}", available.join(", "))]
    Unknown {
        name: String,
        available: Vec<String>,
    },

    #[error(
        "prefetch backend {name:?} is not usable on this system \
         (the kernel does not provide what it needs)"
    )]
    Unavailable { name: String },

    #[error("no prefetch backend is usable on this system")]
    NoneUsable,
}

pub struct PrefetchRegistry {
    entries: BTreeMap<String, Entry>,
}

impl PrefetchRegistry {
    pub fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// 組み込みの 3 つを登録した状態で作る。
    ///
    /// `auto` の優先順位は実測に基づく。同一コーパス 40 ファイルで、readahead と
    /// madvise はどちらも常駐率 100% に達し 1450 MiB/s 前後、read は 100% だが
    /// 341 MiB/s で CPU も多く使う。readahead と madvise の差は測定誤差の範囲
    /// だが、madvise は範囲ごとに mmap/munmap を伴うので readahead を先にする。
    pub fn with_builtins() -> Self {
        let mut registry = Self::empty();
        registry.register_strategy(
            "readahead",
            ReadaheadStrategy,
            ReadaheadStrategy::probe,
            Some(0),
        );
        // `readahead(2)` が ENOSYS のカーネルでも madvise は別 syscall なので
        // 使える。どちらも `force_page_cache_ra()` へ至るが、そこへ入る経路が
        // 違うので、片方が無いことはもう片方が無いことを意味しない。
        registry.register_strategy("madvise", MadviseStrategy, || true, Some(1));
        // 実際に読むので必ず埋まる。最後の砦。
        registry.register_strategy("read", ReadStrategy, || true, Some(2));
        registry
    }

    /// レンジ単位の取得戦略を登録する。第三者が使うのは通常こちら。
    ///
    /// `probe` はこの環境で使えるかを返す。`auto_rank` は自動選択の優先順位で、
    /// `None` を渡すと名指しでのみ選ばれる。
    pub fn register_strategy<S>(
        &mut self,
        name: &str,
        strategy: S,
        probe: fn() -> bool,
        auto_rank: Option<u32>,
    ) where
        S: FetchStrategy + Clone,
    {
        self.register(
            name,
            Box::new(move |concurrency| {
                Box::new(ConcurrentPrefetcher::new(strategy.clone(), concurrency))
            }),
            probe,
            auto_rank,
        );
    }

    /// [`Prefetcher`] を直接登録する。
    ///
    /// レンジ単位では表現できない実装（計画全体をまとめて扱うもの）のための口。
    pub fn register(
        &mut self,
        name: &str,
        factory: Factory,
        probe: fn() -> bool,
        auto_rank: Option<u32>,
    ) {
        self.entries.insert(
            name.to_string(),
            Entry {
                factory,
                probe,
                auto_rank,
            },
        );
    }

    /// 登録済みの名前。エラーメッセージと診断に使う。
    pub fn names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    /// この環境で使える名前だけ。
    pub fn usable_names(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| (entry.probe)())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// 名前から実装を作る。`auto` なら自動選択する。
    pub fn build(
        &self,
        name: &str,
        concurrency: usize,
    ) -> Result<Box<dyn Prefetcher + Send + Sync>, RegistryError> {
        if name == AUTO {
            return self.build_auto(concurrency);
        }

        let Some(entry) = self.entries.get(name) else {
            let mut available = self.names();
            available.push(AUTO.to_string());
            available.sort();
            return Err(RegistryError::Unknown {
                name: name.to_string(),
                available,
            });
        };

        // 使えないものを黙って別のものに差し替えない。名指しした利用者は、
        // 何が動いているかを知っているつもりでいる。
        if !(entry.probe)() {
            return Err(RegistryError::Unavailable {
                name: name.to_string(),
            });
        }

        // ライブラリなので debug に留める。利用者へ「何が動いているか」を
        // 報告するのはアプリ側（CLI）の役目で、そちらは起動時に 1 度だけ出す。
        // ここを info にすると、バックエンドごとに作り直すベンチが騒がしくなる。
        debug!(backend = %name, concurrency, "prefetch backend resolved");
        Ok((entry.factory)(concurrency))
    }

    fn build_auto(
        &self,
        concurrency: usize,
    ) -> Result<Box<dyn Prefetcher + Send + Sync>, RegistryError> {
        let mut candidates: Vec<(u32, &String, &Entry)> = self
            .entries
            .iter()
            .filter_map(|(name, entry)| entry.auto_rank.map(|rank| (rank, name, entry)))
            .collect();
        // 順位が同じなら名前順。選択が実行ごとに揺れないようにする。
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

        for (_, name, entry) in candidates {
            if (entry.probe)() {
                debug!(backend = %name, concurrency, "prefetch backend auto-resolved");
                return Ok((entry.factory)(concurrency));
            }
        }
        Err(RegistryError::NoneUsable)
    }
}

impl Default for PrefetchRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl std::fmt::Debug for PrefetchRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrefetchRegistry")
            .field("names", &self.names())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefetch::{PrefetchPlan, PrefetchReport};
    use crate::stores::Stores;

    #[derive(Debug, Clone, Copy)]
    struct FakeStrategy(&'static str);

    impl FetchStrategy for FakeStrategy {
        fn fetch(&self, _: &std::fs::File, _: i64, length: i64) -> std::io::Result<u64> {
            Ok(length.max(0) as u64)
        }
        fn name(&self) -> &'static str {
            self.0
        }
    }

    #[derive(Debug)]
    struct WholePlanPrefetcher;

    #[async_trait::async_trait]
    impl Prefetcher for WholePlanPrefetcher {
        async fn execute(&self, _: &PrefetchPlan, _: &Stores) -> PrefetchReport {
            PrefetchReport::default()
        }
        fn name(&self) -> &'static str {
            "whole-plan"
        }
    }

    #[test]
    fn builtins_are_all_registered() {
        let registry = PrefetchRegistry::with_builtins();
        assert_eq!(registry.names(), vec!["madvise", "read", "readahead"]);
    }

    #[test]
    fn a_named_backend_resolves_to_itself() {
        let registry = PrefetchRegistry::with_builtins();
        for name in ["readahead", "madvise", "read"] {
            let prefetcher = registry.build(name, 1).expect(name);
            assert_eq!(prefetcher.name(), name);
        }
    }

    #[test]
    fn auto_picks_the_lowest_rank_that_probes_true() {
        let mut registry = PrefetchRegistry::empty();
        registry.register_strategy("slow", FakeStrategy("slow"), || true, Some(9));
        registry.register_strategy("fast", FakeStrategy("fast"), || true, Some(1));
        registry.register_strategy("broken", FakeStrategy("broken"), || false, Some(0));

        let chosen = registry.build(AUTO, 1).expect("something is usable");
        assert_eq!(chosen.name(), "fast", "使えないものは順位が上でも飛ばす");
    }

    #[test]
    fn auto_ignores_entries_without_a_rank() {
        // 名指し専用のバックエンドを自動で選ばない。
        let mut registry = PrefetchRegistry::empty();
        registry.register_strategy("manual", FakeStrategy("manual"), || true, None);
        assert!(matches!(
            registry.build(AUTO, 1),
            Err(RegistryError::NoneUsable)
        ));
        assert_eq!(registry.build("manual", 1).unwrap().name(), "manual");
    }

    #[test]
    fn auto_is_deterministic_when_ranks_tie() {
        // 同順位が複数あるとき、実行ごとに選択が揺れると再現しない。
        let mut registry = PrefetchRegistry::empty();
        registry.register_strategy("bbb", FakeStrategy("bbb"), || true, Some(0));
        registry.register_strategy("aaa", FakeStrategy("aaa"), || true, Some(0));

        for _ in 0..5 {
            assert_eq!(registry.build(AUTO, 1).unwrap().name(), "aaa");
        }
    }

    #[test]
    fn an_unknown_name_lists_what_is_available() {
        // 「そんな値はない」より「使えるのはこれ」のほうが役に立つ。
        let registry = PrefetchRegistry::with_builtins();
        let err = match registry.build("readhead", 1) {
            Err(err) => err,
            Ok(_) => panic!("a misspelled backend name must not resolve"),
        };
        let message = err.to_string();
        assert!(message.contains("readhead"), "{message}");
        assert!(
            message.contains("readahead"),
            "正しい綴りが候補に出る: {message}"
        );
        assert!(message.contains("auto"), "auto も候補に含む: {message}");
    }

    #[test]
    fn a_named_but_unusable_backend_is_an_error_not_a_substitution() {
        // 名指しした利用者は何が動いているか知っているつもりでいる。黙って
        // 別のものに差し替えると、ベンチ結果の意味が変わる。
        let mut registry = PrefetchRegistry::empty();
        registry.register_strategy("absent", FakeStrategy("absent"), || false, Some(0));
        registry.register_strategy("present", FakeStrategy("present"), || true, Some(1));

        assert!(matches!(
            registry.build("absent", 1),
            Err(RegistryError::Unavailable { .. })
        ));
    }

    #[test]
    fn nothing_usable_is_reported_rather_than_panicking() {
        let mut registry = PrefetchRegistry::empty();
        registry.register_strategy("absent", FakeStrategy("absent"), || false, Some(0));
        assert!(matches!(
            registry.build(AUTO, 1),
            Err(RegistryError::NoneUsable)
        ));
    }

    #[test]
    fn a_third_party_can_register_a_whole_plan_prefetcher() {
        // レンジ単位で表現できない実装のための口が実際に使えること。
        let mut registry = PrefetchRegistry::with_builtins();
        registry.register(
            "whole-plan",
            Box::new(|_| Box::new(WholePlanPrefetcher)),
            || true,
            None,
        );

        assert_eq!(
            registry.build("whole-plan", 1).unwrap().name(),
            "whole-plan"
        );
        assert_eq!(
            registry.build(AUTO, 1).unwrap().name(),
            "readahead",
            "rank なしなので auto には出てこない"
        );
    }

    #[test]
    fn registering_the_same_name_twice_replaces_it() {
        // プラグインが組み込みを差し替えられること。黙って両方存在するより、
        // 後勝ちで 1 つに決まるほうが挙動を説明しやすい。
        let mut registry = PrefetchRegistry::with_builtins();
        registry.register_strategy("readahead", FakeStrategy("shim"), || true, Some(0));
        assert_eq!(registry.build("readahead", 1).unwrap().name(), "shim");
        assert_eq!(registry.names().len(), 3, "名前は増えない");
    }

    #[test]
    fn usable_names_excludes_what_cannot_run() {
        let mut registry = PrefetchRegistry::empty();
        registry.register_strategy("yes", FakeStrategy("yes"), || true, Some(0));
        registry.register_strategy("no", FakeStrategy("no"), || false, Some(1));
        assert_eq!(registry.usable_names(), vec!["yes"]);
    }

    #[test]
    fn every_builtin_is_usable_on_this_host() {
        // Linux なら 3 つとも動くはず。動かないものがあるなら probe か環境の
        // どちらかがおかしい。
        let registry = PrefetchRegistry::with_builtins();
        assert_eq!(
            registry.usable_names(),
            vec!["madvise", "read", "readahead"]
        );
    }
}
