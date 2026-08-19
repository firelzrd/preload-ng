//! ベンチの実装。
//!
//! いずれもページキャッシュを落とすので root が要る。`cargo test` から呼ばれる
//! `#[test]` は純粋なロジック（判定・整形）だけで、drop_caches には触れない。

pub mod accuracy;
pub mod backends;
pub mod residency;
pub mod startup;
