#![forbid(unsafe_code)]

//! open されたファイルが実行形式かどうか。
//!
//! # なぜ実行形式で分けるのか
//!
//! open されたファイルには 2 種類ある。プログラムの一部として毎回同じものが
//! 読まれるもの（実行ファイル、`dlopen` されるものを含むライブラリ）と、入力と
//! して実行ごとに変わるもの（grep の検索対象、開いた文書、ログ）。prefetch が
//! 当たるのは前者だけで、後者は exe からは予測できない。
//!
//! 実測では、open 由来の map のうち実行形式でないものが件数で 87%、合計 111 GiB
//! （RAM の 3 倍超）を占め、ホーム以下を再帰 grep した 1 回で 597 万件が入った。
//!
//! マップされているファイル（`/proc/[pid]/maps`）は種類を問わず学習する。
//! フォント、アイコンキャッシュ、locale-archive のようにプログラムが決める
//! 資源で、量もプロセスのアドレス空間で抑えられる。ここで調べるのは open
//! されただけのファイルに限る。
//!
//! # 判定は読み込む側の目印に合わせる
//!
//! | 形式 | 読み込む側 | 目印 |
//! |---|---|---|
//! | ELF | カーネル、ld.so | マジック `\x7fELF` |
//! | MZ（PE と DOS） | Wine/Proton、.NET | マジック `MZ` |
//! | `.jar` | JVM（クラスパスはファイル名で選ぶ） | 拡張子 |
//! | `.asar` | Electron（`resources/app.asar` を名前で探す） | 拡張子 |
//!
//! PE を入れるのは、Wine がセクションのアラインメントがページに揃っていない
//! PE（他社製のアプリやゲームの大半）を、先頭 4 KiB だけ mmap して本体を
//! `read()` で無名メモリへ読むため。マップからはヘッダしか見えない（実測:
//! 2 MB の `MediaCoder.exe` で 4096 バイト）。`.jar` と `.asar` も mmap されずに
//! 読まれる。`.jar` を拡張子で見るのは、ZIP のマジックが `.docx` や `.epub` と
//! 共通で区別の役に立たないから。
//!
//! `.py`、`.pyc`、`.js`、`.class` は入れない。ローダーは名前で選ぶが、ほとんどは
//! 共有のインタプリタが引数に応じて読むもので、exe からは予測できない。

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// 中身で判定する形式のマジック。
const MAGICS: [&[u8]; 2] = [b"\x7fELF", b"MZ"];

/// 名前で判定する形式の拡張子（大文字小文字を問わない）。
const EXTENSIONS: [&str; 2] = ["jar", "asar"];

/// 開いたファイル `file`（パス `path`）が実行形式か。読めなければ中身では判定しない。
///
/// 位置指定読みなので、`file` のオフセットは動かさない。
pub(crate) fn is_executable(file: &File, path: &Path) -> bool {
    has_executable_extension(path) || starts_with_executable_magic(file)
}

/// パスを開いて [`is_executable`] を調べる。開けなければ拡張子だけで判定する。
pub(crate) fn is_executable_path(path: &Path) -> bool {
    has_executable_extension(path)
        || File::open(path).is_ok_and(|file| starts_with_executable_magic(&file))
}

fn has_executable_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

fn starts_with_executable_magic(file: &File) -> bool {
    let mut head = [0u8; 4];
    let Ok(n) = file.read_at(&mut head, 0) else {
        return false;
    };
    let head = &head[..n];
    MAGICS.iter().any(|magic| head.starts_with(magic))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn native_executables_are_recognised_by_their_magic() {
        assert!(is_executable_path(Path::new("/bin/sh")), "ELF");
        assert!(is_executable_path(&std::env::current_exe().unwrap()));

        let dir = tempfile::tempdir().unwrap();
        // 拡張子が何であれ、中身が PE なら実行形式（Wine は名前でなく中身を見る）。
        let pe = write(dir.path(), "GAME.BIN", b"MZ\x90\x00\x03\x00");
        assert!(is_executable_path(&pe), "MZ");
    }

    #[test]
    fn archives_of_code_are_recognised_by_their_name() {
        let dir = tempfile::tempdir().unwrap();
        // 中身は ZIP（.docx と同じマジック）。区別できるのは名前だけ。
        let jar = write(dir.path(), "Core.jar", b"PK\x03\x04");
        let asar = write(dir.path(), "app.asar", b"\x04\x00\x00\x00");
        let upper = write(dir.path(), "LEGACY.JAR", b"PK\x03\x04");
        let docx = write(dir.path(), "report.docx", b"PK\x03\x04");
        assert!(is_executable_path(&jar));
        assert!(is_executable_path(&asar));
        assert!(is_executable_path(&upper), "大文字の拡張子");
        assert!(!is_executable_path(&docx), "同じ ZIP でも文書は入力");
    }

    #[test]
    fn data_short_and_missing_files_are_not_executable() {
        let dir = tempfile::tempdir().unwrap();
        let text = write(dir.path(), "notes.txt", b"an ELF file starts with \x7fELF");
        assert!(!is_executable_path(&text), "途中に現れても実行形式ではない");
        assert!(
            !is_executable_path(&write(dir.path(), "m", b"M")),
            "1 バイト"
        );
        assert!(!is_executable_path(&write(dir.path(), "e", b"")), "空");
        for name in ["script.py", "mod.pyc", "index.js", "Main.class"] {
            assert!(
                !is_executable_path(&write(dir.path(), name, b"#!x")),
                "{name}: 共有インタプリタが引数に応じて読む"
            );
        }
        assert!(!is_executable_path(&dir.path().join("missing")));
        assert!(!is_executable_path(dir.path()), "ディレクトリ");
    }

    #[test]
    fn checking_does_not_move_the_file_offset() {
        use std::io::{Read, Seek};
        let mut file = File::open("/bin/sh").unwrap();
        file.seek(std::io::SeekFrom::Start(1)).unwrap();
        assert!(is_executable(&file, Path::new("/bin/sh")));
        let mut next = [0u8; 3];
        file.read_exact(&mut next).unwrap();
        assert_eq!(&next, b"ELF");
    }
}
