#![forbid(unsafe_code)]

//! Line splitting for reading plugin pipes.
//!
//! `BufRead::lines()` is not used, for two reasons.
//!
//! - **Line length has no upper bound.** A plugin that keeps writing without
//!   sending a newline makes the daemon's memory grow without limit for that
//!   one line.
//! - **It returns `Err` on a line that is not UTF-8.** If the caller treats
//!   that as a connection failure, one broken line tears down the whole read.
//!
//! Here, a line over the limit and a line that is not UTF-8 are each returned
//! as one "unusable line", and reading continues. The excess is read and
//! discarded rather than kept in the buffer.

use std::io::{self, BufRead};

/// One line returned by [`BoundedLines`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Line {
    Text(String),
    /// Over the limit. The contents have been read and discarded.
    TooLong,
    /// Not readable as UTF-8.
    NotUtf8,
}

/// A line iterator with an upper bound on line length. The trailing `\n` (and `\r\n`) is removed.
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
                    // EOF. A last line that does not end in a newline is also returned as a line.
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
                        // Drop what was accumulated too. The contents of an
                        // overlong line are not used.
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
        // Use a small capacity so that a line spanning several fill_buf calls is exercised.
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
        // `lines()` returns Err here, and with `map_while(Result::ok)` reading
        // stopped.
        assert_eq!(
            lines(b"before\n\xff\xfe\nafter\n", 64),
            vec![text("before"), Line::NotUtf8, text("after")]
        );
    }

    #[test]
    fn memory_does_not_grow_with_an_endless_line() {
        // Nothing is accumulated past the limit. Even for a 10 MiB line, at most the limit is kept.
        let input = vec![b'a'; 10 * 1024 * 1024];
        assert_eq!(lines(&input, 1024), vec![Line::TooLong]);
    }
}
