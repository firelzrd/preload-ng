//! 計測値の要約。
//!
//! 平均と標準偏差ではなく中央値と MAD を使う。コールドスタートの計測は、他プロセスの
//! I/O やスケジューリングの都合で稀に大きく外れた値を含む。平均はその 1 点に
//! 引きずられ、標準偏差はさらに強く引きずられるので、「速くなった」の判定が
//! 外れ値次第になってしまう。中央値と MAD はどちらも外れ値に鈍い。

use serde::{Deserialize, Serialize};

/// 標本の要約。単位は呼び出し側の責任（秒でも回数でもよい）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub samples: usize,
    pub median: f64,
    /// Median absolute deviation。ばらつきの頑健な尺度。
    pub mad: f64,
    pub min: f64,
    pub max: f64,
}

impl Summary {
    /// 標本から要約を作る。空なら `None`。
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

    /// `self` を基準として `other` がどれだけ速いか（1.0 = 変化なし、2.0 = 2 倍速い）。
    ///
    /// 分母が 0 のときは `None`。0 を特別扱いせず無限大を返すと、レポートに
    /// `inf` が並んで比較不能になる。
    pub fn speedup_over(&self, other: &Summary) -> Option<f64> {
        if other.median == 0.0 {
            return None;
        }
        Some(self.median / other.median)
    }

    /// 差がノイズ幅を超えているか。
    ///
    /// 両者の MAD の和より中央値の差が大きいときだけ「有意」とする。厳密な検定では
    /// ないが、「MAD が 5ms あるのに中央値が 1ms 動いた」を改善として報告しないため
    /// の下限としては機能する。回帰判定を誤検知だらけにしないほうが、見逃しを
    /// 減らすより重要（誤検知が続くと誰も見なくなる）。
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
        // これが平均ではなく中央値を使う理由。
        let clean = [10.0, 10.0, 10.0, 10.0, 10.0];
        let with_spike = [10.0, 10.0, 10.0, 10.0, 1000.0];

        let a = Summary::from_samples(&clean).unwrap();
        let b = Summary::from_samples(&with_spike).unwrap();
        assert_eq!(a.median, b.median, "1 点の外れ値で中央値は動かない");

        let mean_clean: f64 = clean.iter().sum::<f64>() / clean.len() as f64;
        let mean_spike: f64 = with_spike.iter().sum::<f64>() / with_spike.len() as f64;
        assert!(
            mean_spike > mean_clean * 10.0,
            "平均なら 10 倍以上動いてしまう"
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
        // 中央値 5、各偏差 [4,2,0,2,4] → その中央値は 2。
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
        // `inf` をレポートに書くと比較不能になる。
        let a = Summary::from_samples(&[1.0]).unwrap();
        let zero = Summary::from_samples(&[0.0]).unwrap();
        assert_eq!(a.speedup_over(&zero), None);
    }

    #[test]
    fn a_change_within_noise_is_not_significant() {
        // MAD 2 同士で中央値が 1 しか動いていない。改善として報告してはいけない。
        let a = Summary::from_samples(&[1.0, 3.0, 5.0, 7.0, 9.0]).unwrap();
        let b = Summary::from_samples(&[2.0, 4.0, 6.0, 8.0, 10.0]).unwrap();
        assert_eq!(a.mad, 2.0);
        assert_eq!(b.mad, 2.0);
        assert!(!a.differs_from(&b), "1 < 2+2 なのでノイズの範囲");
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
