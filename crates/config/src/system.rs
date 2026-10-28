#![forbid(unsafe_code)]

use crate::sort_strategy::SortStrategy;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::time::Duration;

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct System {
    pub doscan: bool,
    pub dopredict: bool,

    /// Autosave interval for state persistence.
    #[serde_as(as = "serde_with::DurationSeconds")]
    pub autosave: Duration,

    /// Exe path prefixes ("!" means deny).
    pub exeprefix: Vec<String>,

    /// Map path prefixes ("!" means deny).
    pub mapprefix: Vec<String>,

    /// Prefetch sort strategy.
    pub sortstrategy: SortStrategy,

    /// Max number of concurrent prefetch workers. Default: 1.
    ///
    /// Omitting the key does **not** mean "use every core". The container is
    /// `#[serde(default)]`, so a missing key is filled from [`System::default`],
    /// which is `Some(1)`. `None` is only reachable when a `System` is built in
    /// code; the daemon then falls back to `available_parallelism()`. To go
    /// wider than one worker, write the number.
    ///
    /// 0 disables prefetch entirely.
    pub prefetch_concurrency: Option<usize>,

    /// How long to cache admission rejections.
    #[serde_as(as = "serde_with::DurationSeconds")]
    pub policy_cache_ttl: Duration,

    /// Maximum number of cached admission rejections. 0 disables caching.
    pub policy_cache_capacity: usize,

    /// Enable fanotify file-open monitoring for broader prefetch coverage.
    pub fanotify: bool,

    /// Prefetch backend by name, or "auto" to pick the best usable one.
    ///
    /// A name rather than a fixed set of values, so a backend added by a
    /// third-party crate is selectable the same way the built-in ones are.
    /// Validation happens at startup against what is actually registered,
    /// which lets a typo be answered with the list of available names instead
    /// of a parse error that cannot mention them.
    pub prefetch_backend: String,

    /// How many cycles to trust a "this map is already cached" observation.
    ///
    /// Confirming residency costs an mmap/mincore/munmap round trip per map
    /// (~14us). On a machine with spare memory the page cache already holds
    /// what is needed, so nearly every planned map is resident and re-checking
    /// them dominates the cycle. Remembering the answer for a few cycles
    /// removes that cost.
    ///
    /// The memory of it is dropped early whenever available memory falls
    /// noticeably, since that is when eviction actually happens. Set to 0 to
    /// re-check every cycle.
    pub residency_ttl_cycles: u64,

    /// The most one segment of the plan may hold, in MiB. Default 256; 0 removes the cap.
    ///
    /// The plan is read in segments of 1/16 of the memory budget, and memory is looked at
    /// again only between segments. With a large budget (right after boot) a segment would
    /// otherwise be gigabytes: half a minute of reading on a hard disk without checking
    /// memory once. Within a segment the maps are put in disk order, so a larger cap sorts
    /// over more files on a rotating disk at the price of checking memory less often.
    pub prefetch_segment_mib: u64,

    /// External observation plugins, launched as child processes.
    ///
    /// Each speaks newline-delimited JSON over stdout; see
    /// `docs/plugin-protocol.md`. They are peers of the built-in procfs and
    /// fanotify sources, so a plugin failing shrinks the observation rather
    /// than stopping the daemon.
    pub plugin: Vec<crate::PluginSpec>,

    /// External predictor plugin, launched as a child process.
    ///
    /// Singular, unlike `plugin`: only one predictor runs. When it does not
    /// answer within its timeout the built-in predictor is used for that cycle,
    /// and the status snapshot reports the substitution — otherwise an operator
    /// would read benchmark numbers believing they measured their own model.
    pub predictor: Option<crate::PredictorSpec>,

    /// Expose runtime status on a Unix socket for `preload-ng top`.
    ///
    /// The socket carries the paths of running executables, so it is created
    /// mode 0600 inside a 0700 directory. Disable it if even that is more
    /// exposure than you want; the daemon works the same either way.
    pub status_socket: bool,
}

impl Default for System {
    fn default() -> Self {
        Self {
            doscan: true,
            dopredict: true,
            autosave: Duration::from_secs(3600),
            mapprefix: vec![
                "!/proc/".into(),
                "!/sys/".into(),
                "!/dev/".into(),
                "!/tmp/".into(),
                "!/run/".into(),
                "/".into(),
            ],
            exeprefix: vec!["!/usr/sbin/".into(), "!/usr/local/sbin/".into(), "/".into()],
            sortstrategy: SortStrategy::Block,
            prefetch_concurrency: Some(1),
            policy_cache_ttl: Duration::from_secs(300),
            policy_cache_capacity: 1024,
            fanotify: true,
            prefetch_backend: "auto".to_string(),
            residency_ttl_cycles: 5,
            prefetch_segment_mib: 256,
            plugin: Vec::new(),
            predictor: None,
            status_socket: true,
        }
    }
}

impl System {}
