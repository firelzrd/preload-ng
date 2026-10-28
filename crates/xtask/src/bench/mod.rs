//! Benchmark implementations.
//!
//! All of them drop the page cache, so they need root. The `#[test]`s run by `cargo test`
//! cover only pure logic (judging and formatting) and never touch drop_caches.

pub mod accuracy;
pub mod backends;
pub mod residency;
pub mod startup;
