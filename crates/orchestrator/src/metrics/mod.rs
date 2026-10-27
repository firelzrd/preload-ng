#![forbid(unsafe_code)]

mod accuracy;

pub use accuracy::{
    AccuracyTracker, AccuracyView, Config as AccuracyConfig, ObservedOpen, PrefetchRecord,
};
