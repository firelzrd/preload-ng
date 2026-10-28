#![forbid(unsafe_code)]

//! Name resolution for prefetch backends.
//!
//! The config's `prefetch_backend` is a name (a string), and this module
//! resolves it to an implementation. The three built-ins are registered from
//! the start, and those registered with
//! [`PrefetchRegistry::register_strategy`] sit alongside them. Registration is
//! static, so using a third-party implementation means adding that crate as a
//! dependency, adding one line that registers it right after
//! `PrefetchRegistry::with_builtins()` in `cli`, which builds the registry,
//! and rebuilding.
//!
//! # Why a name rather than an enum
//!
//! `prefetch_backend` used to be `enum PrefetchBackend`, and adding a value
//! required editing the config crate. Not only could third parties not add
//! one, but forgetting to update the `match` in `cli` silently selected a
//! different backend.
//!
//! A name loses validation at parse time, but in exchange startup can report
//! an error listing the registered names. When `prefetch_backend =
//! "readhead"` is misspelled, saying "the usable ones are auto, madvise, read,
//! readahead" is more helpful than "no such value".

use crate::prefetch::strategy::{FetchStrategy, MadviseStrategy, ReadStrategy, ReadaheadStrategy};
use crate::prefetch::{ConcurrentPrefetcher, Prefetcher};
use std::collections::BTreeMap;
use tracing::debug;

/// Setting this name in the config selects automatically from the usable ones.
pub const AUTO: &str = "auto";

type Factory = Box<dyn Fn(usize) -> Box<dyn Prefetcher + Send + Sync> + Send + Sync>;

struct Entry {
    factory: Factory,
    /// Whether it is usable in this environment.
    probe: fn() -> bool,
    /// Priority under [`AUTO`]. Smaller is tried first. `None` is excluded from
    /// automatic selection.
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

    /// Creates a registry with the three built-ins registered.
    ///
    /// The `auto` priorities are based on measurements. On the same corpus of
    /// 40 files, readahead and madvise both reached 100% residency at around
    /// 1450 MiB/s; read reached 100% but at 341 MiB/s and with more CPU. The
    /// difference between readahead and madvise is within measurement error,
    /// but madvise does an mmap/munmap per range, so readahead goes first.
    pub fn with_builtins() -> Self {
        let mut registry = Self::empty();
        registry.register_strategy(
            "readahead",
            ReadaheadStrategy,
            ReadaheadStrategy::probe,
            Some(0),
        );
        // On a kernel where `readahead(2)` is ENOSYS, madvise is a different
        // syscall and still works. Both lead to `force_page_cache_ra()`, but
        // the paths into it differ, so one being missing does not mean the
        // other is.
        registry.register_strategy("madvise", MadviseStrategy, || true, Some(1));
        // Actually reads, so it always fills. The last resort.
        registry.register_strategy("read", ReadStrategy, || true, Some(2));
        registry
    }

    /// Registers a per-range fetch strategy. This is what third parties normally use.
    ///
    /// `probe` returns whether it is usable in this environment. `auto_rank` is
    /// the priority for automatic selection; passing `None` means it is chosen
    /// only by name.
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

    /// Registers a [`Prefetcher`] directly.
    ///
    /// The entry point for implementations a per-range strategy cannot express
    /// (ones that handle the whole plan at once).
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

    /// Registered names. Used in error messages and diagnostics.
    pub fn names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    /// Only the names usable in this environment.
    pub fn usable_names(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| (entry.probe)())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Builds an implementation from a name. `auto` selects automatically.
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

        // Do not silently substitute something else for an unusable backend.
        // A user who named one believes they know what is running.
        if !(entry.probe)() {
            return Err(RegistryError::Unavailable {
                name: name.to_string(),
            });
        }

        // This is a library, so keep it at debug. Reporting "what is running"
        // to the user is the application's (the CLI's) job, and it does so
        // once at startup. Making this info would make benchmarks, which
        // rebuild per backend, noisy.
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
        // Ties in rank go by name, so the choice does not vary between runs.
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
        assert_eq!(
            chosen.name(),
            "fast",
            "unusable ones are skipped even if ranked higher"
        );
    }

    #[test]
    fn auto_ignores_entries_without_a_rank() {
        // A backend meant only for naming is not selected automatically.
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
        // With several of the same rank, a choice that varies per run is not reproducible.
        let mut registry = PrefetchRegistry::empty();
        registry.register_strategy("bbb", FakeStrategy("bbb"), || true, Some(0));
        registry.register_strategy("aaa", FakeStrategy("aaa"), || true, Some(0));

        for _ in 0..5 {
            assert_eq!(registry.build(AUTO, 1).unwrap().name(), "aaa");
        }
    }

    #[test]
    fn an_unknown_name_lists_what_is_available() {
        // "These are usable" is more helpful than "no such value".
        let registry = PrefetchRegistry::with_builtins();
        let err = match registry.build("readhead", 1) {
            Err(err) => err,
            Ok(_) => panic!("a misspelled backend name must not resolve"),
        };
        let message = err.to_string();
        assert!(message.contains("readhead"), "{message}");
        assert!(
            message.contains("readahead"),
            "the correct spelling appears as a candidate: {message}"
        );
        assert!(
            message.contains("auto"),
            "auto is also a candidate: {message}"
        );
    }

    #[test]
    fn a_named_but_unusable_backend_is_an_error_not_a_substitution() {
        // A user who named a backend believes they know what is running.
        // Silently substituting something else changes what benchmark results mean.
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
        // The entry point for implementations a per-range strategy cannot express actually works.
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
            "it has no rank, so it does not come up under auto"
        );
    }

    #[test]
    fn registering_the_same_name_twice_replaces_it() {
        // A plugin can replace a built-in. Having one decided by last-wins is
        // easier to explain than both silently existing.
        let mut registry = PrefetchRegistry::with_builtins();
        registry.register_strategy("readahead", FakeStrategy("shim"), || true, Some(0));
        assert_eq!(registry.build("readahead", 1).unwrap().name(), "shim");
        assert_eq!(
            registry.names().len(),
            3,
            "the number of names does not grow"
        );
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
        // On Linux all three should work. If one does not, either the probe or
        // the environment is wrong.
        let registry = PrefetchRegistry::with_builtins();
        assert_eq!(
            registry.usable_names(),
            vec!["madvise", "read", "readahead"]
        );
    }
}
