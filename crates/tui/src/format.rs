//! 表示用の数値整形。
//!
//! すべて純関数。TUI の描画コードから切り離してあるのは、桁揃えや丸めの誤りが
//! 一番起きやすく、かつ端末を起動せずに検証できる部分だから。

use std::time::Duration;

/// バイト数を人間が読める単位にする。
///
/// 1024 進で、小数点以下 1 桁。KiB 未満はバイトのまま整数で出す（`0.1 KiB` より
/// `64 B` のほうが読みやすい）。
pub fn bytes(value: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if value < 1024 {
        return format!("{value} B");
    }

    let mut scaled = value as f64;
    let mut unit = 0usize;
    while scaled >= 1024.0 && unit + 1 < UNITS.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    format!("{scaled:.1} {}", UNITS[unit])
}

/// 0.0..=1.0 の比率をパーセント表記にする。
///
/// 範囲外の値は丸めずにそのまま出す。丸めて隠すと、比率計算のバグが表示上
/// 正常に見えてしまう。
pub fn percent(ratio: f32) -> String {
    if !ratio.is_finite() {
        return "--".to_string();
    }
    format!("{:.1}%", ratio * 100.0)
}

/// 所要時間をミリ秒表記にする。tick の各段は概ね 0.1ms〜100ms の範囲に収まる。
pub fn millis(value: Duration) -> String {
    format!("{:.1} ms", value.as_secs_f64() * 1000.0)
}

/// 稼働時間を `HH:MM:SS` にする。日をまたぐ場合は時間が 24 を超えて増える。
///
/// `3d 04:05:06` のような表記にしないのは、桁数が変わるとヘッダの幅が動いて
/// 落ち着かないため。
pub fn uptime(value: Duration) -> String {
    let total = value.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// 比率をゲージ用の 0..=100 に落とす。範囲外はクランプする。
///
/// ratatui の `Gauge::percent` は 100 を超えるとパニックするので、ここで必ず
/// 止める。表示のために値を歪めているので、実数はゲージのラベルに別途出すこと。
pub fn gauge_percent(ratio: f32) -> u16 {
    if !ratio.is_finite() || ratio <= 0.0 {
        return 0;
    }
    ((ratio * 100.0).round() as i64).clamp(0, 100) as u16
}

/// 長いパスを右端優先で切り詰める。
///
/// 左を削るのは、`/usr/lib/x86_64-linux-gnu/...` のような前置きより末尾の
/// ファイル名のほうが識別に効くため。
pub fn truncate_path(path: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= width {
        return path.to_string();
    }
    if width <= 1 {
        return "…".to_string();
    }
    let tail: String = chars[chars.len() - (width - 1)..].iter().collect();
    format!("…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_below_a_kib_stay_integral() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
    }

    #[test]
    fn bytes_scale_by_1024() {
        assert_eq!(bytes(1024), "1.0 KiB");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn bytes_saturate_at_the_largest_unit() {
        // u64::MAX は 16 EiB 相当。PiB で頭打ちになり、指数表記に化けないこと。
        let s = bytes(u64::MAX);
        assert!(s.ends_with(" PiB"), "got {s}");
        assert!(!s.contains('e'), "指数表記になっていない: {s}");
    }

    #[test]
    fn percent_formats_one_decimal() {
        assert_eq!(percent(0.0), "0.0%");
        assert_eq!(percent(0.782), "78.2%");
        assert_eq!(percent(1.0), "100.0%");
    }

    #[test]
    fn percent_shows_nan_as_dashes() {
        assert_eq!(percent(f32::NAN), "--");
        assert_eq!(percent(f32::INFINITY), "--");
    }

    #[test]
    fn percent_does_not_hide_out_of_range_values() {
        // 比率計算がおかしいときに表示が正常に見えてしまわないこと。
        assert_eq!(percent(1.5), "150.0%");
        assert_eq!(percent(-0.2), "-20.0%");
    }

    #[test]
    fn gauge_percent_clamps_without_panicking() {
        assert_eq!(gauge_percent(0.0), 0);
        assert_eq!(gauge_percent(0.5), 50);
        assert_eq!(gauge_percent(1.0), 100);
        assert_eq!(
            gauge_percent(2.0),
            100,
            "Gauge::percent は 100 超でパニックする"
        );
        assert_eq!(gauge_percent(-1.0), 0);
        assert_eq!(gauge_percent(f32::NAN), 0);
    }

    #[test]
    fn uptime_is_zero_padded() {
        assert_eq!(uptime(Duration::from_secs(0)), "00:00:00");
        assert_eq!(uptime(Duration::from_secs(61)), "00:01:01");
        assert_eq!(uptime(Duration::from_secs(3661)), "01:01:01");
    }

    #[test]
    fn uptime_lets_hours_exceed_24() {
        // 日数表記にすると幅が変わってヘッダが動く。時間を伸ばすほうを選ぶ。
        assert_eq!(uptime(Duration::from_secs(90_000)), "25:00:00");
    }

    #[test]
    fn millis_has_one_decimal() {
        assert_eq!(millis(Duration::from_micros(1234)), "1.2 ms");
        assert_eq!(millis(Duration::ZERO), "0.0 ms");
    }

    #[test]
    fn truncate_path_keeps_the_tail() {
        // 収まるものはそのまま。
        assert_eq!(truncate_path("/usr/bin/firefox", 30), "/usr/bin/firefox");
        // 溢れるときは先頭を削る。末尾のファイル名のほうが識別に効く。
        assert_eq!(
            truncate_path("/usr/lib/x86_64/libxul.so", 12),
            "…4/libxul.so"
        );
    }

    #[test]
    fn truncate_path_result_fits_the_width() {
        let long = "/usr/lib/x86_64-linux-gnu/firefox/libxul.so";
        for width in 0..50usize {
            let got = truncate_path(long, width);
            assert!(
                got.chars().count() <= width.max(1),
                "width={width} produced {got:?} ({} chars)",
                got.chars().count()
            );
        }
    }

    #[test]
    fn truncate_path_handles_multibyte() {
        // マルチバイトのマウント名（例: /media/user/ボリューム）で
        // バイト境界を割らないこと。
        let path = "/media/user/ボリューム/game/data.bin";
        let got = truncate_path(path, 10);
        assert_eq!(got.chars().count(), 10);
        assert!(got.starts_with('…'));
    }
}
