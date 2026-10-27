#![forbid(unsafe_code)]

//! プラグインのパイプを読むための行区切り。
//!
//! `BufRead::lines()` は使わない。理由は 2 つある。
//!
//! - **行の長さに上限が無い。** 改行を送らずに書き続けるプラグインがいると、
//!   その 1 行のためにデーモンのメモリが際限なく伸びる。
//! - **UTF-8 でない行で `Err` を返す。** 呼び出し側がそれを接続の失敗として
//!   扱うと、壊れた 1 行で読み取りごと畳まれる。
//!
//! ここでは上限を超えた行と UTF-8 でない行を、それぞれ 1 行分の「使えない行」と
//! して返し、読み取りは続ける。超えた分はバッファに溜めずに読み捨てる。

use std::io::{self, BufRead};

/// [`BoundedLines`] が返す 1 行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Line {
    Text(String),
    /// 上限を超えた。中身は読み捨ててある。
    TooLong,
    /// UTF-8 として読めない。
    NotUtf8,
}

/// 1 行の長さに上限を設けた行イテレータ。末尾の `\n`（と `\r\n`）は取り除く。
pub(crate) struct BoundedLines<R> {
    reader: R,
    max: usize,
}

impl<R: BufRead> BoundedLines<R> {
    pub(crate) fn new(reader: R, max: usize) -> Self {
        Self { reader, max }
    }
}

impl<R: BufRead> Iterator for BoundedLines<R> {
    type Item = io::Result<Line>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut line = Vec::new();
        let mut too_long = false;
        let mut read_any = false;

        loop {
            let (consumed, done) = {
                let available = match self.reader.fill_buf() {
                    Ok(available) => available,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Some(Err(err)),
                };
                if available.is_empty() {
                    // EOF。改行で終わらない最後の行も 1 行として返す。
                    if !read_any {
                        return None;
                    }
                    break;
                }
                read_any = true;
                let (chunk, consumed, done) = match available.iter().position(|&b| b == b'\n') {
                    Some(i) => (&available[..i], i + 1, true),
                    None => (available, available.len(), false),
                };
                if !too_long {
                    if line.len() + chunk.len() > self.max {
                        // 溜めた分も捨てる。上限を超えた行は中身を使わない。
                        too_long = true;
                        line = Vec::new();
                    } else {
                        line.extend_from_slice(chunk);
                    }
                }
                (consumed, done)
            };
            self.reader.consume(consumed);
            if done {
                break;
            }
        }

        if too_long {
            return Some(Ok(Line::TooLong));
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(Ok(match String::from_utf8(line) {
            Ok(text) => Line::Text(text),
            Err(_) => Line::NotUtf8,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    fn lines(input: &[u8], max: usize) -> Vec<Line> {
        // 容量を小さくして、1 行が複数回の fill_buf にまたがる場合を通す。
        BoundedLines::new(BufReader::with_capacity(4, input), max)
            .map(|line| line.expect("reading from memory does not fail"))
            .collect()
    }

    fn text(s: &str) -> Line {
        Line::Text(s.to_string())
    }

    #[test]
    fn splits_on_newlines_like_lines_does() {
        assert_eq!(
            lines(b"one\ntwo\r\n\nlast", 64),
            vec![text("one"), text("two"), text(""), text("last")]
        );
        assert_eq!(lines(b"", 64), Vec::<Line>::new());
        assert_eq!(lines(b"x\n", 64), vec![text("x")]);
    }

    #[test]
    fn an_overlong_line_is_reported_and_reading_continues() {
        assert_eq!(
            lines(b"short\nthis line is too long\nafter\n", 8),
            vec![text("short"), Line::TooLong, text("after")]
        );
    }

    #[test]
    fn a_line_of_exactly_the_limit_is_kept() {
        assert_eq!(lines(b"12345678\n", 8), vec![text("12345678")]);
        assert_eq!(lines(b"123456789\n", 8), vec![Line::TooLong]);
    }

    #[test]
    fn an_overlong_last_line_without_a_newline_is_still_reported() {
        assert_eq!(lines(b"ok\n0123456789", 4), vec![text("ok"), Line::TooLong]);
    }

    #[test]
    fn invalid_utf8_is_one_bad_line_not_the_end_of_the_stream() {
        // `lines()` はここで Err を返し、`map_while(Result::ok)` だと読み取りが
        // 止まっていた。
        assert_eq!(
            lines(b"before\n\xff\xfe\nafter\n", 64),
            vec![text("before"), Line::NotUtf8, text("after")]
        );
    }

    #[test]
    fn memory_does_not_grow_with_an_endless_line() {
        // 上限を超えた後は溜めない。10 MiB の 1 行でも、保持するのは上限まで。
        let input = vec![b'a'; 10 * 1024 * 1024];
        assert_eq!(lines(&input, 1024), vec![Line::TooLong]);
    }
}
