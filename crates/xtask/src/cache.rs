#![deny(unsafe_code)]

//! Page cache manipulation and observation.
//!
//! The benchmarks assume they start from a cold state, so they need both a way to drop the
//! cache and a way to confirm it was really dropped. Measuring without confirming records a
//! meaningless "residency 100%, blazing fast" result as a success on systems where
//! `drop_caches` has no effect.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

/// Drops the page cache, dentries and inodes.
///
/// `sync` is called first because `drop_caches` does not drop dirty pages. Whatever is left
/// behind breaks the "cold" assumption.
///
/// Needs root. When it cannot get it, it **fails explicitly**. Silently falling back to a
/// warm measurement records meaningless numbers as "results" that cannot be told apart later.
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

/// Fraction of the file that is in the page cache (0.0..=1.0).
///
/// An empty file returns 1.0 ("nothing to load" = fully loaded). Returning 0.0 would read as
/// "not resident".
///
/// The benchmarks themselves use [`weighted_residency`] (it weights by byte count). This one
/// is kept for inspecting a single file and for tests that check the behavior of `mincore`
/// itself.
#[allow(dead_code)]
pub fn residency(path: &Path) -> Result<f64> {
    let (resident, total) = residency_pages(path)?;
    if total == 0 {
        return Ok(1.0);
    }
    Ok(resident as f64 / total as f64)
}

/// (resident pages, total pages).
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

    // An mmap with MAP_PRIVATE + PROT_READ does not read in any pages by itself. mincore only
    // answers "is it in the cache now" and has no side effect of loading anything.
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

/// Combines the residency of several files, weighted by byte count.
///
/// A plain average gives a 4 KiB file and a 200 MiB file the same weight, producing the wrong
/// summary "residency is high although the big library is not loaded".
pub fn weighted_residency(paths: &[std::path::PathBuf]) -> Result<f64> {
    let mut resident = 0usize;
    let mut total = 0usize;
    for path in paths {
        // A vanished file does not stop the whole measurement. Files that do not exist are
        // left out.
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

/// Upper bound on residency allowed right after `drop_caches`.
///
/// Do not require a value close to 0. On a running desktop, the shared libraries mapped by
/// running processes are faulted back in right after drop_caches, so a few percent always
/// comes back (measured at 5.3%; with a 5% threshold the measurement never started).
///
/// The point of this check is not to guarantee "completely cold" but **to detect that
/// `drop_caches` had no effect at all**. If it had no effect, residency stays close to 100%,
/// so 25% tells the two apart well enough. The actual value appears in the cold column of
/// the results table, so readers can judge it from there.
pub const COLD_THRESHOLD: f64 = 0.25;

/// Checks that `drop_caches` actually took effect.
///
/// Measuring where it had no effect records "residency 100%, blazing fast" as a success.
/// Always check this first.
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
        // Right after writing, the file is in the page cache. mincore must be able to see it.
        let (_dir, path) = temp_file_with(256 * 1024);
        let residency = residency(&path).unwrap();
        assert!(
            residency > 0.9,
            "residency is {residency} right after writing; mincore is not working"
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
        // 0.0 would read as "not resident". There is simply nothing to load.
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
        // A single vanished file does not stop the whole measurement.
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
        // This check prevents the accident of continuing to measure while drop_caches has
        // no effect.
        let (_dir, path) = temp_file_with(256 * 1024);
        let err = assert_cold(std::slice::from_ref(&path), COLD_THRESHOLD).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("still"), "{message}");
        assert!(
            message.contains("cold start"),
            "the message says why this is a problem: {message}"
        );
    }

    #[test]
    fn cold_threshold_leaves_room_for_processes_re_faulting_their_libraries() {
        // 5.3% was observed on real hardware. A threshold close to 0 keeps the measurement
        // from starting at all. On the other hand, when drop_caches has no effect residency
        // is close to 100%, so the detection power is kept.
        const {
            assert!(
                COLD_THRESHOLD > 0.10,
                "no room to tolerate real-world leftovers"
            )
        };
        const {
            assert!(
                COLD_THRESHOLD < 0.50,
                "would miss drop_caches having no effect"
            )
        };
    }

    #[test]
    fn assert_cold_accepts_when_below_threshold() {
        let (_dir, path) = temp_file_with(64 * 1024);
        // A threshold above 1.0 can never be exceeded, so this always passes. Checks the
        // boundary handling.
        assert!(assert_cold(std::slice::from_ref(&path), 1.0).is_ok());
    }
}
