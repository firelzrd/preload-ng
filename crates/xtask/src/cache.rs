#![deny(unsafe_code)]

//! ページキャッシュの操作と観測。
//!
//! ベンチの前提は「冷えた状態から始める」ことなので、キャッシュを落とす手段と、
//! 本当に落ちたかを確かめる手段の両方が要る。落ちたことを確認せずに測ると、
//! `drop_caches` が効いていない環境で「常駐率 100%、爆速」という無意味な結果が
//! 成功として記録される。

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

/// ページキャッシュ・dentry・inode をすべて落とす。
///
/// `sync` を先に呼ぶのは、dirty page が `drop_caches` で落ちないため。落ちない分が
/// 残ると「冷えている」前提が崩れる。
///
/// root が要る。取れないときは**明示的に失敗する**。黙って warm 測定に落ちると、
/// 意味のない数値が「測定結果」として記録され、後から見分けがつかない。
pub fn drop_caches() -> Result<()> {
    let sync = Command::new("sync")
        .status()
        .context("failed to run sync before dropping caches")?;
    if !sync.success() {
        bail!("sync failed with {sync}");
    }

    let output = Command::new("sudo")
        .args(["-n", "sysctl", "-w", "vm.drop_caches=3"])
        .output()
        .context("failed to spawn sudo; is it installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "could not drop the page cache: {}\n\
             These benchmarks measure cold-start behaviour and are meaningless without it.\n\
             Grant passwordless sudo for sysctl, or run the whole command as root.",
            stderr.trim()
        );
    }

    Ok(())
}

/// ファイルのうちページキャッシュに載っている割合（0.0..=1.0）。
///
/// 空ファイルは 1.0 を返す（「載せるものがない」= 完全に載っている）。0.0 にすると
/// 「常駐していない」と読めてしまう。
///
/// ベンチ本体は [`weighted_residency`] を使う（バイト数で重み付けするため）。
/// こちらは 1 ファイルを調べたいときと、`mincore` の挙動そのものを検証する
/// テストのために残してある。
#[allow(dead_code)]
pub fn residency(path: &Path) -> Result<f64> {
    let (resident, total) = residency_pages(path)?;
    if total == 0 {
        return Ok(1.0);
    }
    Ok(resident as f64 / total as f64)
}

/// (常駐ページ数, 全ページ数)。
pub fn residency_pages(path: &Path) -> Result<(usize, usize)> {
    use nix::sys::mman;
    use std::num::NonZeroUsize;

    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open {} for residency check", path.display()))?;
    let len = file.metadata()?.len() as usize;
    if len == 0 {
        return Ok((0, 0));
    }

    let page_size = page_size();
    let pages = len.div_ceil(page_size);
    let map_len = NonZeroUsize::new(len).expect("len > 0 checked above");

    // MAP_PRIVATE + PROT_READ の mmap 自体はページを読み込まない。mincore は
    // 「今キャッシュにあるか」を答えるだけで、載せる副作用はない。
    #[allow(unsafe_code)]
    let addr = unsafe {
        mman::mmap(
            None,
            map_len,
            mman::ProtFlags::PROT_READ,
            mman::MapFlags::MAP_PRIVATE,
            &file,
            0,
        )
        .with_context(|| format!("mmap failed for {}", path.display()))?
    };

    let mut vec = vec![0u8; pages];
    #[allow(unsafe_code)]
    let rc = unsafe { libc::mincore(addr.as_ptr(), len, vec.as_mut_ptr()) };
    let err = std::io::Error::last_os_error();

    #[allow(unsafe_code)]
    unsafe {
        let _ = mman::munmap(addr, len);
    }

    if rc != 0 {
        return Err(err).with_context(|| format!("mincore failed for {}", path.display()));
    }

    let resident = vec.iter().filter(|&&b| b & 1 != 0).count();
    Ok((resident, pages))
}

/// 複数ファイルの常駐率を、バイト数で重み付けして合算する。
///
/// 単純平均だと 4 KiB のファイルと 200 MiB のファイルが同じ重みになり、
/// 「大きいライブラリが載っていないのに常駐率が高い」という誤った要約になる。
pub fn weighted_residency(paths: &[std::path::PathBuf]) -> Result<f64> {
    let mut resident = 0usize;
    let mut total = 0usize;
    for path in paths {
        // 消えたファイルで計測全体を止めない。存在しないものは対象外。
        let Ok((r, t)) = residency_pages(path) else {
            continue;
        };
        resident += r;
        total += t;
    }
    if total == 0 {
        return Ok(1.0);
    }
    Ok(resident as f64 / total as f64)
}

pub fn page_size() -> usize {
    #[allow(unsafe_code)]
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size <= 0 { 4096 } else { size as usize }
}

/// `drop_caches` 直後に許容する常駐率の上限。
///
/// 0 に近い値を要求してはいけない。稼働中のデスクトップでは、実行中のプロセスが
/// マップしている共有ライブラリが drop_caches の直後に再フォルトされるため、
/// 数パーセントは必ず戻る（実測で 5.3% になり、閾値 5% では計測が始まらなかった）。
///
/// この検査の目的は「完全に冷えていること」の保証ではなく、**`drop_caches` が
/// まったく効いていない状態を検出すること**。効いていなければ常駐率は 100% 近く
/// のままなので、25% で十分に区別できる。実際の値は結果表の cold 列に出るので、
/// 読み手はそちらで判断できる。
pub const COLD_THRESHOLD: f64 = 0.25;

/// `drop_caches` が実際に効いたことを確かめる。
///
/// 効いていない環境で測ると「常駐率 100%、爆速」が成功として記録される。前段で
/// 必ず確認する。
pub fn assert_cold(paths: &[std::path::PathBuf], threshold: f64) -> Result<()> {
    let residency = weighted_residency(paths)?;
    if residency > threshold {
        bail!(
            "page cache is still {:.1}% warm after drop_caches (threshold {:.1}%).\n\
             Measurements taken from here would not describe a cold start.\n\
             At this level the cache was almost certainly not dropped at all \
             (a few percent returning immediately is normal on a live desktop, \
             since running processes re-fault their mapped libraries).",
            residency * 100.0,
            threshold * 100.0
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_file_with(bytes: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&vec![0x5au8; bytes]).unwrap();
        file.sync_all().unwrap();
        (dir, path)
    }

    #[test]
    fn page_size_is_sane() {
        let size = page_size();
        assert!(size >= 4096, "page size {size}");
        assert!(size.is_power_of_two(), "page size {size}");
    }

    #[test]
    fn just_written_file_is_resident() {
        // 書いた直後はページキャッシュに載っている。mincore がそれを見えること。
        let (_dir, path) = temp_file_with(256 * 1024);
        let residency = residency(&path).unwrap();
        assert!(
            residency > 0.9,
            "書いた直後なのに常駐率が {residency}。mincore が機能していない"
        );
    }

    #[test]
    fn residency_pages_counts_whole_file() {
        let (_dir, path) = temp_file_with(10 * page_size());
        let (_resident, total) = residency_pages(&path).unwrap();
        assert_eq!(total, 10);
    }

    #[test]
    fn empty_file_is_fully_resident_not_zero() {
        // 0.0 だと「常駐していない」と読める。載せるものがないだけ。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty");
        std::fs::File::create(&path).unwrap();
        assert_eq!(residency(&path).unwrap(), 1.0);
        assert_eq!(residency_pages(&path).unwrap(), (0, 0));
    }

    #[test]
    fn missing_file_is_an_error() {
        let err = residency(Path::new("/nonexistent/preload-ng-xtask-test")).unwrap_err();
        assert!(format!("{err:#}").contains("failed to open"), "{err:#}");
    }

    #[test]
    fn weighted_residency_skips_missing_files() {
        // 消えたファイル 1 つで計測全体を止めない。
        let (_dir, path) = temp_file_with(64 * 1024);
        let paths = vec![path, std::path::PathBuf::from("/nonexistent/xtask-test")];
        let value = weighted_residency(&paths).unwrap();
        assert!(value > 0.9, "{value}");
    }

    #[test]
    fn weighted_residency_of_nothing_is_one() {
        assert_eq!(weighted_residency(&[]).unwrap(), 1.0);
    }

    #[test]
    fn assert_cold_rejects_a_warm_cache() {
        // drop_caches が効いていないのに測り続けてしまう事故を防ぐ検査。
        let (_dir, path) = temp_file_with(256 * 1024);
        let err = assert_cold(std::slice::from_ref(&path), COLD_THRESHOLD).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("still"), "{message}");
        assert!(
            message.contains("cold start"),
            "なぜ問題なのかが書かれていること: {message}"
        );
    }

    #[test]
    fn cold_threshold_leaves_room_for_processes_re_faulting_their_libraries() {
        // 実機で 5.3% を観測した。0 に近い閾値では計測そのものが始まらない。
        // 一方、drop_caches が効いていない場合は 100% 近くになるので、
        // 検出力は保たれる。
        const { assert!(COLD_THRESHOLD > 0.10, "現実の残留を許容する余地がない") };
        const { assert!(COLD_THRESHOLD < 0.50, "効いていない状態を見逃す") };
    }

    #[test]
    fn assert_cold_accepts_when_below_threshold() {
        let (_dir, path) = temp_file_with(64 * 1024);
        // 閾値 1.0 超えは起こりえないので必ず通る。境界の扱いの確認。
        assert!(assert_cold(std::slice::from_ref(&path), 1.0).is_ok());
    }
}
