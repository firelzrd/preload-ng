//! Summaries of measurements.
//!
//! Uses the median and MAD instead of the mean and standard deviation. Cold-start
//! measurements occasionally contain wild outliers caused by other processes' I/O or by
//! scheduling. The mean gets dragged by that one point and the standard deviation even more
//! so, which makes the "it got faster" verdict depend on outliers. The median and MAD are
//! both insensitive to outliers.

use serde::{Deserialize, Serialize};

/// Summary of a sample. Units are the caller's responsibility (seconds or counts both work).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub samples: usize,
    pub median: f64,
    /// Median absolute deviation, a robust measure of spread.
    pub mad: f64,
    pub min: f64,
    pub max: f64,
}

impl Summary {
    /// Builds a summary from a sample. `None` if empty.
    pub fn from_samples(values: &[f64]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);

        let median = median_of_sorted(&sorted);
        let mut deviations: Vec<f64> = sorted.iter().map(|v| (v - median).abs()).collect();
        deviations.sort_by(f64::total_cmp);

        Some(Self {
            samples: sorted.len(),
            median,
            mad: median_of_sorted(&deviations),
            min: sorted[0],
            max: sorted[sorted.len() - 1],
        })
    }

    /// How much faster `other` is, with `self` as the baseline (1.0 = no change, 2.0 = twice
    /// as fast).
    ///
    /// `None` when the denominator is 0. Returning infinity instead of special-casing 0
    /// fills the report with `inf` and makes it impossible to compare.
    pub fn speedup_over(&self, other: &Summary) -> Option<f64> {
        if other.median == 0.0 {
            return None;
        }
        Some(self.median / other.median)
    }

    /// Whether the difference exceeds the noise.
    ///
    /// Counts as "significant" only when the difference of the medians is larger than the sum
    /// of both MADs. It is not a rigorous test, but it works as a floor that keeps "the median
    /// moved 1ms while the MAD is 5ms" from being reported as an improvement. Keeping the
    /// regression check free of false positives matters more than missing fewer real changes
    /// (when false positives keep coming, nobody looks anymore).
    pub fn differs_from(&self, other: &Summary) -> bool {
        (self.median - other.median).abs() > self.mad + other.mad
    }
}

fn median_of_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_samples_have_no_summary() {
        assert!(Summary::from_samples(&[]).is_none());
    }

    #[test]
    fn median_of_odd_and_even_counts() {
        assert_eq!(Summary::from_samples(&[3.0, 1.0, 2.0]).unwrap().median, 2.0);
        assert_eq!(
            Summary::from_samples(&[4.0, 1.0, 3.0, 2.0]).unwrap().median,
            2.5
        );
    }

    #[test]
    fn median_resists_a_single_outlier() {
        // This is why the median is used instead of the mean.
        let clean = [10.0, 10.0, 10.0, 10.0, 10.0];
        let with_spike = [10.0, 10.0, 10.0, 10.0, 1000.0];

        let a = Summary::from_samples(&clean).unwrap();
        let b = Summary::from_samples(&with_spike).unwrap();
        assert_eq!(
            a.median, b.median,
            "a single outlier does not move the median"
        );

        let mean_clean: f64 = clean.iter().sum::<f64>() / clean.len() as f64;
        let mean_spike: f64 = with_spike.iter().sum::<f64>() / with_spike.len() as f64;
        assert!(
            mean_spike > mean_clean * 10.0,
            "the mean would move by more than 10x"
        );
    }

    #[test]
    fn mad_is_zero_for_constant_samples() {
        let s = Summary::from_samples(&[5.0; 7]).unwrap();
        assert_eq!(s.mad, 0.0);
        assert_eq!(s.min, 5.0);
        assert_eq!(s.max, 5.0);
    }

    #[test]
    fn mad_measures_spread() {
        // Median 5, deviations [4,2,0,2,4] -> their median is 2.
        let s = Summary::from_samples(&[1.0, 3.0, 5.0, 7.0, 9.0]).unwrap();
        assert_eq!(s.median, 5.0);
        assert_eq!(s.mad, 2.0);
    }

    #[test]
    fn speedup_is_a_ratio_of_medians() {
        let slow = Summary::from_samples(&[100.0]).unwrap();
        let fast = Summary::from_samples(&[25.0]).unwrap();
        assert_eq!(slow.speedup_over(&fast), Some(4.0));
    }

    #[test]
    fn speedup_against_zero_is_undefined_not_infinite() {
        // Writing `inf` into the report makes it impossible to compare.
        let a = Summary::from_samples(&[1.0]).unwrap();
        let zero = Summary::from_samples(&[0.0]).unwrap();
        assert_eq!(a.speedup_over(&zero), None);
    }

    #[test]
    fn a_change_within_noise_is_not_significant() {
        // Both have MAD 2 and the median moved by only 1. This must not be reported as an
        // improvement.
        let a = Summary::from_samples(&[1.0, 3.0, 5.0, 7.0, 9.0]).unwrap();
        let b = Summary::from_samples(&[2.0, 4.0, 6.0, 8.0, 10.0]).unwrap();
        assert_eq!(a.mad, 2.0);
        assert_eq!(b.mad, 2.0);
        assert!(!a.differs_from(&b), "1 < 2+2, so within the noise");
    }

    #[test]
    fn a_change_beyond_noise_is_significant() {
        let a = Summary::from_samples(&[1.0, 3.0, 5.0, 7.0, 9.0]).unwrap();
        let b = Summary::from_samples(&[21.0, 23.0, 25.0, 27.0, 29.0]).unwrap();
        assert!(a.differs_from(&b), "20 > 2+2");
    }

    #[test]
    fn significance_is_symmetric() {
        let a = Summary::from_samples(&[1.0, 2.0, 3.0]).unwrap();
        let b = Summary::from_samples(&[50.0, 60.0, 70.0]).unwrap();
        assert_eq!(a.differs_from(&b), b.differs_from(&a));
    }
}
