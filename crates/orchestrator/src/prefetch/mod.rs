#![deny(unsafe_code)]

mod executor;
mod plan;
mod planner;
mod prefetcher;
mod residency;
mod strategy;

pub use executor::ConcurrentPrefetcher;
pub use plan::{PrefetchPlan, PrefetchReport};
pub use planner::{GreedyPrefetchPlanner, PrefetchPlanner};
pub use prefetcher::{NoopPrefetcher, Prefetcher};
pub use residency::ResidencyCache;
pub use strategy::{FetchStrategy, MadviseStrategy, ReadStrategy, ReadaheadStrategy};
