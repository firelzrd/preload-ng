#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// mountinfo の `major:minor` フィールドを解いたもの。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DevId {
    pub(super) major: u64,
    pub(super) dev: u64,
}

/// mountinfo の `major:minor` を `DevId` に変換する。
pub(super) fn parse_majmin(majmin: &str) -> Option<DevId> {
    let (major, minor) = majmin.split_once(':')?;
    let major: u64 = major.parse().ok()?;
    let minor: u64 = minor.parse().ok()?;
    Some(DevId {
        major,
        dev: nix::sys::stat::makedev(major, minor),
    })
}

/// mountinfo が空白・タブ・改行・バックスラッシュに使う 8 進エスケープを解く。
///
/// procfs クレートは mountinfo のフィールドをそのまま `PathBuf` にするだけで
/// エスケープを解かない（procfs-core 0.18.0 の `MountInfo::from_line`）。
/// そのため解除は呼び出し側の責任になる。
pub(super) fn decode_mount_path(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    if !bytes.contains(&b'\\') {
        return path.to_path_buf();
    }

    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match octal_escape(&bytes[index..]) {
            Some(byte) => {
                decoded.push(byte);
                index += 4;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }

    PathBuf::from(OsString::from_vec(decoded))
}

/// 先頭が `\NNN` 形式の 8 進エスケープなら 1 バイトに解く。
///
/// 1 バイトに収まらない値（`\400` 以上）は非エスケープとして扱う。カーネルが
/// エスケープするのは 空白・タブ・改行・バックスラッシュの 4 つだけなので、
/// それ以外の並びは元のバイト列としてそのまま残すのが正しい。
fn octal_escape(bytes: &[u8]) -> Option<u8> {
    let &[b'\\', high, mid, low, ..] = bytes else {
        return None;
    };
    let digit = |d: u8| matches!(d, b'0'..=b'7').then(|| u16::from(d - b'0'));
    let value = digit(high)? * 64 + digit(mid)? * 8 + digit(low)?;
    u8::try_from(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn majmin_is_parsed_into_device_number() {
        let root = parse_majmin("259:2").expect("valid majmin");
        assert_eq!(root.major, 259);
        assert_eq!(root.dev, nix::sys::stat::makedev(259, 2));

        let anon = parse_majmin("0:52").expect("valid majmin");
        assert_eq!(anon.major, 0);
        assert_eq!(anon.dev, nix::sys::stat::makedev(0, 52));
    }

    #[test]
    fn malformed_majmin_is_rejected() {
        assert!(parse_majmin("").is_none());
        assert!(parse_majmin("8").is_none());
        assert!(parse_majmin("a:b").is_none());
        assert!(parse_majmin("8:").is_none());
        assert!(parse_majmin(":2").is_none());
    }

    #[test]
    fn mountinfo_escapes_are_decoded() {
        assert_eq!(
            decode_mount_path(Path::new("/run/media/andy/My\\040Games")),
            Path::new("/run/media/andy/My Games")
        );
        assert_eq!(
            decode_mount_path(Path::new("/mnt/Steam\\134Library")),
            Path::new("/mnt/Steam\\Library")
        );
        assert_eq!(
            decode_mount_path(Path::new("/mnt/tab\\011sep")),
            Path::new("/mnt/tab\tsep")
        );
    }

    #[test]
    fn paths_without_backslash_are_returned_unchanged() {
        let path = Path::new("/media/user/ボリューム");
        assert_eq!(decode_mount_path(path), path);
    }

    #[test]
    fn incomplete_or_invalid_escapes_are_left_alone() {
        // 末尾が 4 バイトに満たない
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\04")),
            Path::new("/mnt/a\\04")
        );
        // 8 進数でない
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\x41")),
            Path::new("/mnt/a\\x41")
        );
        // 8 と 9 は 8 進数の桁ではない
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\089")),
            Path::new("/mnt/a\\089")
        );
        // 0o400 以上は 1 バイトに収まらないので非エスケープ扱い
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\777")),
            Path::new("/mnt/a\\777")
        );
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\400")),
            Path::new("/mnt/a\\400")
        );
        // 0o377 は境界の内側
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\377"))
                .as_os_str()
                .len(),
            7
        );
    }

    #[test]
    fn decoding_is_idempotent_for_already_decoded_paths() {
        let once = decode_mount_path(Path::new("/mnt/My\\040Games"));
        let twice = decode_mount_path(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn non_utf8_bytes_survive_decoding() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        // 不正な UTF-8 バイト 0xFF を含み、かつエスケープも含むパス
        let raw = OsString::from_vec(b"/mnt/\xff\\040x".to_vec());
        let decoded = decode_mount_path(Path::new(&raw));
        let expected = OsString::from_vec(b"/mnt/\xff x".to_vec());
        assert_eq!(decoded.as_os_str(), expected.as_os_str());
    }
}
