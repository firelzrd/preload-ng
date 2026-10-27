#![forbid(unsafe_code)]

//! open されたファイルが実行形式（ELF）かどうか。
//!
//! # なぜ ELF で分けるのか
//!
//! open されたファイルには 2 種類ある。プログラムの一部として毎回同じものが
//! 読まれるもの（実行ファイル、`dlopen` されるものを含む共有ライブラリ）と、
//! 入力として実行ごとに変わるもの（grep の検索対象、開いた文書、ログ）。
//! prefetch が当たるのは前者だけで、後者は exe からは予測できない。
//!
//! 実測では、open 由来の map のうち ELF でないものが件数で 87%、合計 111 GiB
//! （RAM の 3 倍超）を占め、ホーム以下を再帰 grep した 1 回で 597 万件が
//! 入った。ELF は件数・サイズとも一桁小さい。
//!
//! マップされているファイル（`/proc/[pid]/maps`）は種類を問わず学習する。
//! フォント、アイコンキャッシュ、locale-archive のようにプログラムが決める
//! 資源で、量もプロセスのアドレス空間で抑えられる。ここで調べるのは
//! open されただけのファイルに限る。

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

const ELF_MAGIC: [u8; 4] = *b"\x7fELF";

/// 先頭 4 バイトが ELF マジックか。読めなければ `false`。
///
/// 位置指定読みなので、`file` のオフセットは動かさない。
pub(crate) fn starts_with_elf_magic(file: &File) -> bool {
    let mut magic = [0u8; 4];
    matches!(file.read_at(&mut magic, 0), Ok(4)) && magic == ELF_MAGIC
}

/// パスを開いて [`starts_with_elf_magic`] を調べる。開けなければ `false`。
pub(crate) fn is_elf(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| starts_with_elf_magic(&file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_real_executable_is_elf() {
        assert!(is_elf(Path::new("/bin/sh")));
        assert!(is_elf(&std::env::current_exe().unwrap()));
    }

    #[test]
    fn text_short_and_missing_files_are_not_elf() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "an ELF file starts with \x7fELF").unwrap();
        // 先頭が一致しなければ、途中に現れても ELF ではない。
        assert!(!is_elf(&text));

        let short = dir.path().join("short");
        std::fs::write(&short, b"\x7fEL").unwrap();
        assert!(!is_elf(&short), "4 バイトに満たない");

        assert!(!is_elf(&dir.path().join("missing")));
        assert!(!is_elf(dir.path()), "ディレクトリは読めない");
    }

    #[test]
    fn checking_does_not_move_the_file_offset() {
        use std::io::{Read, Seek};
        let mut file = File::open("/bin/sh").unwrap();
        file.seek(std::io::SeekFrom::Start(1)).unwrap();
        assert!(starts_with_elf_magic(&file));
        let mut next = [0u8; 3];
        file.read_exact(&mut next).unwrap();
        assert_eq!(&next, b"ELF");
    }
}
