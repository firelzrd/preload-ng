#![forbid(unsafe_code)]

//! Whether an opened file is an executable format.
//!
//! # Why split by executable format
//!
//! Opened files come in two kinds. Those read as part of the program, the
//! same ones every time (executables, and libraries including those loaded
//! with `dlopen`), and those that are input and change from run to run (the
//! files grep searches, opened documents, logs). Prefetch only pays off for
//! the former; the latter cannot be predicted from the exe.
//!
//! In measurements, maps from opens that were not executable formats made up
//! 87% by count and 111 GiB in total (over 3x RAM), and a single recursive
//! grep under the home directory added 5.97 million entries.
//!
//! Mapped files (`/proc/[pid]/maps`) are learned regardless of kind. They are
//! resources the program decides on, such as fonts, icon caches and
//! locale-archive, and their volume is bounded by the process's address
//! space. Only files that were merely opened are checked here.
//!
//! # The check follows the marker the loader uses
//!
//! | Format | Loader | Marker |
//! |---|---|---|
//! | ELF | kernel, ld.so | magic `\x7fELF` |
//! | MZ (PE and DOS) | Wine/Proton, .NET | magic `MZ` |
//! | `.jar` | JVM (the classpath selects by file name) | extension |
//! | `.asar` | Electron (looks up `resources/app.asar` by name) | extension |
//!
//! PE is included because, for a PE whose section alignment is not
//! page-aligned (most third-party apps and games), Wine mmaps only the first
//! 4 KiB and reads the body into anonymous memory with `read()`. Only the
//! header is visible from the maps (measured: 4096 bytes for the 2 MB
//! `MediaCoder.exe`). `.jar` and `.asar` are also read without being mmapped.
//! `.jar` is checked by extension because the ZIP magic is shared with
//! `.docx` and `.epub` and does not help tell them apart.
//!
//! `.py`, `.pyc`, `.js` and `.class` are not included. Their loaders select by
//! name, but most of them are read by a shared interpreter according to its
//! arguments, and cannot be predicted from the exe.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Magics of the formats identified by content.
const MAGICS: [&[u8]; 2] = [b"\x7fELF", b"MZ"];

/// Extensions of the formats identified by name (case-insensitive).
const EXTENSIONS: [&str; 2] = ["jar", "asar"];

/// Whether the opened file `fd` (path `path`) is an executable format. If it cannot be read,
/// it is not judged by content.
///
/// The first bytes are read with `pread` on the borrowed descriptor, so its offset does not
/// move and the fanotify reader needs no duplicate descriptor.
pub(crate) fn is_executable_fd(fd: std::os::fd::BorrowedFd<'_>, path: &Path) -> bool {
    if has_executable_extension(path) {
        return true;
    }
    let mut head = [0u8; 4];
    let Ok(n) = nix::sys::uio::pread(fd, &mut head, 0) else {
        return false;
    };
    MAGICS.iter().any(|magic| head[..n].starts_with(magic))
}

/// Opens the path and checks [`is_executable`]. If it cannot be opened, only the extension decides.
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
        // Whatever the extension, PE content is an executable (Wine looks at content, not name).
        let pe = write(dir.path(), "GAME.BIN", b"MZ\x90\x00\x03\x00");
        assert!(is_executable_path(&pe), "MZ");
    }

    #[test]
    fn archives_of_code_are_recognised_by_their_name() {
        let dir = tempfile::tempdir().unwrap();
        // The content is ZIP (same magic as .docx). Only the name tells them apart.
        let jar = write(dir.path(), "Core.jar", b"PK\x03\x04");
        let asar = write(dir.path(), "app.asar", b"\x04\x00\x00\x00");
        let upper = write(dir.path(), "LEGACY.JAR", b"PK\x03\x04");
        let docx = write(dir.path(), "report.docx", b"PK\x03\x04");
        assert!(is_executable_path(&jar));
        assert!(is_executable_path(&asar));
        assert!(is_executable_path(&upper), "upper-case extension");
        assert!(
            !is_executable_path(&docx),
            "a document is input even though it is also ZIP"
        );
    }

    #[test]
    fn data_short_and_missing_files_are_not_executable() {
        let dir = tempfile::tempdir().unwrap();
        let text = write(dir.path(), "notes.txt", b"an ELF file starts with \x7fELF");
        assert!(
            !is_executable_path(&text),
            "appearing mid-file does not make it executable"
        );
        assert!(!is_executable_path(&write(dir.path(), "m", b"M")), "1 byte");
        assert!(!is_executable_path(&write(dir.path(), "e", b"")), "empty");
        for name in ["script.py", "mod.pyc", "index.js", "Main.class"] {
            assert!(
                !is_executable_path(&write(dir.path(), name, b"#!x")),
                "{name}: read by a shared interpreter according to its arguments"
            );
        }
        assert!(!is_executable_path(&dir.path().join("missing")));
        assert!(!is_executable_path(dir.path()), "directory");
    }

    #[test]
    fn checking_does_not_move_the_file_offset() {
        use std::io::{Read, Seek};
        let mut file = File::open("/bin/sh").unwrap();
        file.seek(std::io::SeekFrom::Start(1)).unwrap();
        assert!(is_executable_fd(
            std::os::fd::AsFd::as_fd(&file),
            Path::new("/bin/sh")
        ));
        let mut next = [0u8; 3];
        file.read_exact(&mut next).unwrap();
        assert_eq!(&next, b"ELF");
    }
}
