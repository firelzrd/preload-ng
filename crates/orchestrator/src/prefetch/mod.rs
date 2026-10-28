#![deny(unsafe_code)]

mod executor;
mod plan;
mod planner;
mod prefetcher;
mod registry;
mod residency;
mod strategy;

pub use executor::ConcurrentPrefetcher;
pub use plan::{PrefetchPlan, PrefetchReport};
pub use planner::{GreedyPrefetchPlanner, PrefetchPlanner};
pub use prefetcher::{NoopPrefetcher, Prefetcher};
pub use registry::{AUTO, PrefetchRegistry, RegistryError};
pub use residency::{ResidencyCache, ResidentSlots};
pub use strategy::{FetchStrategy, MadviseStrategy, ReadStrategy, ReadaheadStrategy};
