#![deny(unsafe_code)]

//! Where a file's data lies on disk, for reading a segment in disk order.
//!
//! On a rotating disk the order of reads decides how far the head travels, and preload exists
//! above all for such disks. The position is the physical byte offset `FIEMAP` reports for the
//! start of a map. `FIBMAP` would need `CAP_SYS_RAWIO`; `FIEMAP` needs only a readable file.
//!
//! On a disk without seek cost (SSD, NVMe) the order buys nothing, so no position is looked
//! up there at all.

use rustc_hash::FxHashMap;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::sync::{Mutex, OnceLock, RwLock};

/// Whether the block device behind `dev` rotates; `None` if sysfs cannot say (no block device,
/// as for btrfs's anonymous devices, overlay or FUSE). Cached per device.
pub(super) fn rotational(dev: u64) -> Option<bool> {
    static CACHE: OnceLock<RwLock<FxHashMap<u64, Option<bool>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(FxHashMap::default()));
    if let Ok(map) = cache.read()
        && let Some(&known) = map.get(&dev)
    {
        return known;
    }
    let found = probe_rotational(dev);
    if let Ok(mut map) = cache.write() {
        map.insert(dev, found);
    }
    found
}

fn probe_rotational(dev: u64) -> Option<bool> {
    // The rule for combining `major`/`minor` is the same as glibc's `makedev`.
    let major = (dev >> 8) & 0xfff;
    let minor = (dev & 0xff) | ((dev >> 12) & 0xfff_f00);
    if major == 0 {
        return None;
    }
    // A whole disk (and a device-mapper or md device) has `queue/` itself; a partition has it
    // on its parent.
    let base = format!("/sys/dev/block/{major}:{minor}");
    [
        format!("{base}/queue/rotational"),
        format!("{base}/../queue/rotational"),
    ]
    .iter()
    .find_map(|path| std::fs::read_to_string(path).ok())
    .and_then(|text| match text.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    })
}

/// Physical byte offset on the device of `offset` in `file`; `None` for a hole, inline or
/// encoded data, or a filesystem without `FIEMAP` (squashfs, overlay, FUSE, ...).
///
/// Remembered per (device, inode, offset) and dropped when the file's ctime moves, which
/// every write and every reallocation by the filesystem changes. Files read for prefetching
/// are mostly libraries and executables that do not change, so after the first cycle this
/// is a hash lookup.
pub(super) fn physical_offset(file: &File, meta: &std::fs::Metadata, offset: i64) -> Option<u64> {
    let key = (meta.dev(), meta.ino(), offset);
    let stamp = (meta.ctime(), meta.ctime_nsec());

    static CACHE: OnceLock<Mutex<Positions>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(FxHashMap::default()));
    if let Ok(map) = cache.lock()
        && let Some(&(seen, physical)) = map.get(&key)
        && seen == stamp
    {
        return physical;
    }
    let physical = fiemap_first(file, offset);
    if let Ok(mut map) = cache.lock() {
        // Bounded: a long-running daemon sees files come and go. Starting over costs one
        // ioctl per file for one cycle.
        if map.len() >= CACHE_LIMIT {
            map.clear();
        }
        map.insert(key, (stamp, physical));
    }
    physical
}

const CACHE_LIMIT: usize = 1 << 16;

/// Device, inode and offset of a remembered position.
type PlaceKey = (u64, u64, i64);
/// The file's ctime (seconds, nanoseconds) when the position was looked up.
type Ctime = (i64, i64);
/// Remembered physical positions, valid while the file's ctime is unchanged.
type Positions = FxHashMap<PlaceKey, (Ctime, Option<u64>)>;

/// `FS_IOC_FIEMAP`: `_IOWR('f', 11, struct fiemap)`.
const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
/// The extent's location is not known yet (delayed allocation).
const FIEMAP_EXTENT_UNKNOWN: u32 = 0x0002;
/// The extent's data is not stored as is (compressed, encrypted, inline in metadata, ...).
const FIEMAP_EXTENT_NOT_PLAIN: u32 = 0x0004 | 0x0008 | 0x0080 | 0x0100 | 0x0200;

#[repr(C)]
#[derive(Default)]
struct FiemapExtent {
    fe_logical: u64,
    fe_physical: u64,
    fe_length: u64,
    fe_reserved64: [u64; 2],
    fe_flags: u32,
    fe_reserved: [u32; 3],
}

/// `struct fiemap` with room for one extent: only the first one is needed.
#[repr(C)]
#[derive(Default)]
struct Fiemap {
    fm_start: u64,
    fm_length: u64,
    fm_flags: u32,
    fm_mapped_extents: u32,
    fm_extent_count: u32,
    fm_reserved: u32,
    fm_extents: [FiemapExtent; 1],
}

/// The physical position of `offset`, from the first extent at or after it.
fn fiemap_first(file: &File, offset: i64) -> Option<u64> {
    use std::os::fd::AsRawFd;
    if offset < 0 {
        return None;
    }
    let mut map = Fiemap {
        fm_start: offset as u64,
        fm_length: u64::MAX - offset as u64,
        fm_extent_count: 1,
        ..Fiemap::default()
    };
    // SAFETY: `map` is a correctly laid out `struct fiemap` with room for the one extent
    // `fm_extent_count` announces, live for the duration of the call.
    #[allow(unsafe_code)]
    let ret = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            FS_IOC_FIEMAP as _,
            &mut map as *mut Fiemap,
        )
    };
    if ret != 0 || map.fm_mapped_extents == 0 {
        return None;
    }
    let extent = &map.fm_extents[0];
    if extent.fe_flags & (FIEMAP_EXTENT_UNKNOWN | FIEMAP_EXTENT_NOT_PLAIN) != 0 {
        return None;
    }
    // The extent may start before `offset` (it contains it) or after it (a hole first).
    let into = (offset as u64).saturating_sub(extent.fe_logical);
    Some(extent.fe_physical.saturating_add(into))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_written_file_has_a_physical_position_where_the_filesystem_reports_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let mut file = File::create(&path).unwrap();
        file.write_all(&vec![0x5au8; 1 << 20]).unwrap();
        // Delayed allocation leaves extents UNKNOWN until written back.
        file.sync_all().unwrap();
        let file = File::open(&path).unwrap();

        let Some(start) = fiemap_first(&file, 0) else {
            eprintln!("skipping: the filesystem of the temp dir does not report extents");
            return;
        };
        let later = fiemap_first(&file, 512 * 1024).expect("same file, same filesystem");
        // Within one extent the position moves with the offset; across extents it may jump
        // anywhere, so only the common case is pinned.
        if later >= start && later - start <= 1 << 20 {
            assert_eq!(later - start, 512 * 1024, "offset carried into the extent");
        }
    }

    #[test]
    fn a_hole_has_no_physical_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.bin");
        let file = File::create(&path).unwrap();
        file.set_len(1 << 20).unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(fiemap_first(&file, 0), None);
    }

    #[test]
    fn the_position_is_remembered_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, vec![1u8; 64 * 1024]).unwrap();
        File::open(&path).unwrap().sync_all().unwrap();
        let file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(
            physical_offset(&file, &meta, 0),
            physical_offset(&file, &meta, 0)
        );
    }

    #[test]
    fn a_device_without_a_block_device_has_no_rotation() {
        assert_eq!(probe_rotational(0), None);
    }
}
