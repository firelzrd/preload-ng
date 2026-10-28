//! Number formatting for display.
//!
//! All pure functions. They are kept apart from the TUI drawing code because alignment and
//! rounding mistakes are the most likely there, and they can be verified without a terminal.

use std::time::Duration;

/// Converts a byte count to human-readable units.
///
/// Base 1024, one decimal place. Below a KiB it stays an integer in bytes (`64 B` reads
/// better than `0.1 KiB`).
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

/// Formats a 0.0..=1.0 ratio as a percentage.
///
/// Out-of-range values are shown as is, not clamped. Clamping would hide them and make a
/// bug in the ratio calculation look normal on screen.
pub fn percent(ratio: f32) -> String {
    if !ratio.is_finite() {
        return "--".to_string();
    }
    format!("{:.1}%", ratio * 100.0)
}

/// Formats a duration in milliseconds. Each tick stage mostly falls within 0.1ms to 100ms.
pub fn millis(value: Duration) -> String {
    format!("{:.1} ms", value.as_secs_f64() * 1000.0)
}

/// Formats uptime as `HH:MM:SS`. Past a day, the hours keep growing beyond 24.
///
/// It avoids a form like `3d 04:05:06` because a changing digit count moves the header's
/// width, which is distracting.
pub fn uptime(value: Duration) -> String {
    let total = value.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// Maps a ratio to 0..=100 for a gauge. Out-of-range values are clamped.
///
/// ratatui's `Gauge::percent` panics above 100, so this must always stop it here. The value
/// is distorted for display, so show the real number separately in the gauge's label.
pub fn gauge_percent(ratio: f32) -> u16 {
    if !ratio.is_finite() || ratio <= 0.0 {
        return 0;
    }
    ((ratio * 100.0).round() as i64).clamp(0, 100) as u16
}

/// Shortens a long path, keeping the right end.
///
/// The left side is cut because the trailing file name identifies a file better than a
/// prefix like `/usr/lib/x86_64-linux-gnu/...`.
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
        // u64::MAX is about 16 EiB. It tops out at PiB and must not turn into exponent notation.
        let s = bytes(u64::MAX);
        assert!(s.ends_with(" PiB"), "got {s}");
        assert!(!s.contains('e'), "not in exponent notation: {s}");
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
        // A broken ratio calculation must not look normal on screen.
        assert_eq!(percent(1.5), "150.0%");
        assert_eq!(percent(-0.2), "-20.0%");
    }

    #[test]
    fn gauge_percent_clamps_without_panicking() {
        assert_eq!(gauge_percent(0.0), 0);
        assert_eq!(gauge_percent(0.5), 50);
        assert_eq!(gauge_percent(1.0), 100);
        assert_eq!(gauge_percent(2.0), 100, "Gauge::percent panics above 100");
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
        // A day count would change the width and move the header. Growing the hours is the chosen
        // option.
        assert_eq!(uptime(Duration::from_secs(90_000)), "25:00:00");
    }

    #[test]
    fn millis_has_one_decimal() {
        assert_eq!(millis(Duration::from_micros(1234)), "1.2 ms");
        assert_eq!(millis(Duration::ZERO), "0.0 ms");
    }

    #[test]
    fn truncate_path_keeps_the_tail() {
        // What fits stays as is.
        assert_eq!(truncate_path("/usr/bin/firefox", 30), "/usr/bin/firefox");
        // When it overflows, the head is cut. The trailing file name identifies a file better.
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
        // A multibyte mount name (e.g. /media/user/Données) must not be
        // cut in the middle of a character's bytes.
        let path = "/media/user/Données/game/data.bin";
        let got = truncate_path(path, 10);
        assert_eq!(got.chars().count(), 10);
        assert!(got.starts_with('…'));
    }
}
