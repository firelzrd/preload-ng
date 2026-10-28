#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use procfs::process::MountInfo;
use rustc_hash::FxHashSet;
use tracing::{debug, warn};

/// Parsed `major:minor` field of mountinfo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DevId {
    pub(super) major: u64,
    pub(super) dev: u64,
}

/// Converts a mountinfo `major:minor` into a `DevId`.
pub(super) fn parse_majmin(majmin: &str) -> Option<DevId> {
    let (major, minor) = majmin.split_once(':')?;
    let major: u64 = major.parse().ok()?;
    let minor: u64 = minor.parse().ok()?;
    Some(DevId {
        major,
        dev: nix::sys::stat::makedev(major, minor),
    })
}

/// Decodes the octal escapes mountinfo uses for space, tab, newline and backslash.
///
/// The procfs crate only turns mountinfo fields into a `PathBuf` as they are and does not
/// decode the escapes (`MountInfo::from_line` in procfs-core 0.18.0), so decoding is the
/// caller's responsibility.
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

/// Decodes a leading octal escape of the form `\NNN` into one byte.
///
/// Values that do not fit in one byte (`\400` and above) are treated as not being escapes. The
/// kernel escapes only four characters (space, tab, newline and backslash), so any other
/// sequence is correctly left as the original bytes.
fn octal_escape(bytes: &[u8]) -> Option<u8> {
    let &[b'\\', high, mid, low, ..] = bytes else {
        return None;
    };
    let digit = |d: u8| matches!(d, b'0'..=b'7').then(|| u16::from(d - b'0'));
    let value = digit(high)? * 64 + digit(mid)? * 8 + digit(low)?;
    u8::try_from(value).ok()
}

/// Minimal nodev set used when `/proc/filesystems` cannot be read.
///
/// An empty set would mark even pseudo file systems and flood the event queue.
const FALLBACK_NODEV: &[&str] = &[
    "autofs",
    "bdev",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "cifs",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "ecryptfs",
    "efivarfs",
    "fuse",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nfs",
    "nfs4",
    "overlay",
    "pipefs",
    "proc",
    "pstore",
    "ramfs",
    "resctrl",
    "securityfs",
    "smb3",
    "sockfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];

/// File systems that are always marked because, although registered as nodev, they are backed
/// by a real device.
///
/// zfs uses an anonymous device per dataset, so if it is registered as nodev it slips through
/// both rules. Once it is confirmed on real machines that it is not nodev, this constant becomes
/// a harmless no-op.
const ALWAYS_MARK_FS: &[&str] = &["zfs"];

/// Set of file system names that `/proc/filesystems` classifies as nodev.
#[derive(Debug, Clone)]
pub(super) struct NodevSet(FxHashSet<String>);

impl NodevSet {
    /// Parses the contents of `/proc/filesystems`. Each line is `nodev\t<name>` or `\t<name>`.
    pub(super) fn parse(contents: &str) -> Self {
        let mut set = FxHashSet::default();
        for line in contents.lines() {
            let mut fields = line.split_whitespace();
            if let (Some("nodev"), Some(name)) = (fields.next(), fields.next()) {
                set.insert(name.to_owned());
            }
        }
        Self(set)
    }

    /// Builds the minimal nodev set used when `/proc/filesystems` cannot be read.
    ///
    /// A separate constructor that just turns `FALLBACK_NODEV` into a set. It is called from the
    /// failure path of `from_proc` and can also be checked directly by tests.
    pub(super) fn fallback() -> Self {
        Self(FALLBACK_NODEV.iter().map(|s| (*s).to_owned()).collect())
    }

    pub(super) fn from_proc() -> Self {
        match std::fs::read_to_string("/proc/filesystems") {
            Ok(contents) => Self::parse(&contents),
            Err(err) => {
                warn!(
                    ?err,
                    "failed to read /proc/filesystems; using fallback nodev list"
                );
                Self::fallback()
            }
        }
    }

    pub(super) fn contains(&self, fs_type: &str) -> bool {
        self.0.contains(fs_type)
    }
}

/// Mount on which a fanotify mark is placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MarkTarget {
    pub(super) mount_point: PathBuf,
    pub(super) expected_dev: u64,
    pub(super) fs_type: String,
}

/// Extracts the base type from a notation with a subtype, such as `fuse.ntfs-3g`.
///
/// It is `pub(super)` because it is also used to detect the problem of the over-mount check
/// (fstat) in `marks.rs` possibly blocking on FUSE (C1).
pub(super) fn base_fs_type(fs_type: &str) -> &str {
    fs_type.split_once('.').map_or(fs_type, |(base, _)| base)
}

/// Selects the mounts to mark.
///
/// The decision consists of two rules and one exception. Lines whose `majmin` fails to parse
/// are skipped, because none of the rules can be evaluated for them.
///
/// 1. Mark if the base type is not nodev in `/proc/filesystems`. This keeps file systems on
///    real disks that use anonymous devices, such as btrfs.
/// 2. Mark if the major number is not 0. This keeps file systems whose base type is nodev but
///    that are backed by a real block device, such as `fuse.ntfs-3g`.
/// 3. The file system backing `/` is always marked as long as its `majmin` parses. This keeps
///    fanotify from being disabled entirely when `/` is an overlay, as in containers or live
///    ISOs.
pub(super) fn select_mark_targets(mounts: &[MountInfo], nodev: &NodevSet) -> Vec<MarkTarget> {
    let mut targets = Vec::new();

    for mount in mounts {
        let Some(dev) = parse_majmin(&mount.majmin) else {
            debug!(
                mount_point = %mount.mount_point.display(),
                majmin = %mount.majmin,
                "failed to parse majmin; skipping mount"
            );
            continue;
        };
        let base = base_fs_type(&mount.fs_type);
        let is_root = mount.mount_point == Path::new("/");

        let keep =
            is_root || ALWAYS_MARK_FS.contains(&base) || !nodev.contains(base) || dev.major != 0;
        if !keep {
            continue;
        }

        targets.push(MarkTarget {
            mount_point: decode_mount_path(&mount.mount_point),
            expected_dev: dev.dev,
            fs_type: mount.fs_type.clone(),
        });
    }

    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use procfs::process::MountInfo;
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
        let path = Path::new("/media/user/Données");
        assert_eq!(decode_mount_path(path), path);
    }

    #[test]
    fn incomplete_or_invalid_escapes_are_left_alone() {
        // Fewer than 4 bytes left at the end
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\04")),
            Path::new("/mnt/a\\04")
        );
        // Not octal
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\x41")),
            Path::new("/mnt/a\\x41")
        );
        // 8 and 9 are not octal digits
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\089")),
            Path::new("/mnt/a\\089")
        );
        // 0o400 and above do not fit in one byte, so they are not treated as escapes
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\777")),
            Path::new("/mnt/a\\777")
        );
        assert_eq!(
            decode_mount_path(Path::new("/mnt/a\\400")),
            Path::new("/mnt/a\\400")
        );
        // 0o377 is just inside the bound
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

        // Path containing the invalid UTF-8 byte 0xFF as well as an escape
        let raw = OsString::from_vec(b"/mnt/\xff\\040x".to_vec());
        let decoded = decode_mount_path(Path::new(&raw));
        let expected = OsString::from_vec(b"/mnt/\xff x".to_vec());
        assert_eq!(decoded.as_os_str(), expected.as_os_str());
    }

    /// mountinfo captured from a real machine. Includes an ext4 root, EFI, an external NTFS
    /// drive, snap squashfs, CIFS, FUSE and pseudo file systems.
    const REAL_MOUNTINFO: &str = "\
24 30 0:22 / /sys rw,nosuid,nodev,noexec,relatime shared:7 - sysfs sysfs rw
25 30 0:23 / /proc rw,nosuid,nodev,noexec,relatime shared:13 - proc proc rw
28 30 0:25 / /run rw,nosuid,nodev,noexec,relatime shared:5 - tmpfs tmpfs rw,size=3214152k,mode=755,inode64
30 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,lazytime,discard,errors=remount-ro
45 30 7:0 / /snap/bare/5 ro,nodev,relatime shared:22 - squashfs /dev/loop0 ro,errors=continue
46 30 7:1 / /snap/core24/1643 ro,nodev,relatime shared:23 - squashfs /dev/loop1 ro,errors=continue
110 30 259:1 / /boot/efi rw,relatime shared:38 - vfat /dev/nvme0n1p1 rw,fmask=0077,dmask=0077
1038 30 0:52 / /nas/shared rw,relatime shared:544 - cifs //server/shared rw,vers=3.1.1,username=user
1212 1125 0:57 / /run/user/1000/gvfs rw,nosuid,nodev,relatime shared:657 - fuse.gvfsd-fuse gvfsd-fuse rw,user_id=1000
1637 30 8:2 / /media/user/Données rw,nosuid,nodev,relatime shared:818 - ntfs3 /dev/sda2 rw,uid=1000,windows_names";

    /// Excerpt captured from /proc/filesystems on a real machine.
    const REAL_FILESYSTEMS: &str = "\
nodev\tsysfs
nodev\tproc
nodev\ttmpfs
nodev\tcgroup2
nodev\tfuse
nodev\tfusectl
nodev\toverlay
nodev\tcifs
nodev\tsmb3
nodev\tecryptfs
\tsquashfs
\tfuseblk
\text4
\tbtrfs
\tvfat
\tntfs3";

    fn mounts(text: &str) -> Vec<MountInfo> {
        text.lines()
            .map(|line| MountInfo::from_line(line).expect("valid mountinfo line"))
            .collect()
    }

    fn target_paths(targets: &[MarkTarget]) -> Vec<String> {
        targets
            .iter()
            .map(|t| t.mount_point.display().to_string())
            .collect()
    }

    #[test]
    fn nodev_flags_are_parsed_from_proc_filesystems() {
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        assert!(nodev.contains("tmpfs"));
        assert!(nodev.contains("fuse"));
        assert!(nodev.contains("overlay"));
        assert!(nodev.contains("cifs"));
        assert!(!nodev.contains("ext4"));
        assert!(!nodev.contains("squashfs"));
        assert!(!nodev.contains("fuseblk"));
        assert!(!nodev.contains("btrfs"));
    }

    #[test]
    fn empty_or_malformed_filesystems_input_yields_empty_set() {
        assert!(NodevSet::parse("").0.is_empty());
        assert!(NodevSet::parse("nodev").0.is_empty());
        assert!(NodevSet::parse("\n\n").0.is_empty());
    }

    #[test]
    fn non_nodev_first_field_is_not_registered_as_nodev() {
        // A two-field line whose first field is not "nodev" is not registered as nodev.
        // A mutation to `Some(_)` would pass this, but the real implementation should fail it.
        let nodev = NodevSet::parse("ext4\tsomething");
        assert!(!nodev.contains("something"));
        assert!(nodev.0.is_empty());
    }

    #[test]
    fn real_mountinfo_selects_disk_backed_filesystems_only() {
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(REAL_MOUNTINFO), &nodev);
        assert_eq!(
            target_paths(&targets),
            vec![
                "/",
                "/snap/bare/5",
                "/snap/core24/1643",
                "/boot/efi",
                "/media/user/Données",
            ]
        );
    }

    #[test]
    fn root_is_marked_even_when_its_filesystem_is_excluded() {
        // A configuration where / is an overlay, as in containers or live ISOs
        let text = "\
1 0 0:31 / / rw,relatime shared:1 - overlay overlay rw,lowerdir=/a,upperdir=/b
2 1 0:25 / /run rw,nosuid shared:5 - tmpfs tmpfs rw,mode=755";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/"]);
    }

    #[test]
    fn block_backed_fuse_is_marked_and_network_fuse_is_not() {
        let text = "\
1 0 8:5 / /mnt/win rw,relatime shared:1 - fuse.ntfs-3g /dev/sda5 rw,user_id=0
2 0 0:60 / /mnt/remote rw,relatime shared:2 - fuse.sshfs user@host:/ rw,user_id=1000
3 0 8:6 / /mnt/exfat rw,relatime shared:3 - fuseblk /dev/sdb1 rw,user_id=0";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/mnt/win", "/mnt/exfat"]);

        let win = targets
            .iter()
            .find(|t| t.mount_point == Path::new("/mnt/win"))
            .expect("/mnt/win is marked");
        assert_eq!(win.expected_dev, nix::sys::stat::makedev(8, 5));
        assert_eq!(win.fs_type, "fuse.ntfs-3g");
    }

    #[test]
    fn btrfs_subvolumes_each_produce_a_target() {
        // btrfs gives each subvolume its own anonymous device (`0:xx`), so expected_dev differs
        // per subvolume even when they are backed by the same physical disk. The assert_ne!
        // below checks that.
        let text = "\
1 0 0:40 /@ / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,subvol=/@
2 0 0:41 /@home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvol=/@home";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/", "/home"]);
        assert_ne!(targets[0].expected_dev, targets[1].expected_dev);
    }

    #[test]
    fn mount_point_escapes_are_decoded_in_targets() {
        let text =
            "1 0 8:9 / /run/media/andy/My\\040Games rw,relatime shared:1 - ext4 /dev/sdc1 rw";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/run/media/andy/My Games"]);
    }

    #[test]
    fn zfs_is_marked_despite_anonymous_device() {
        let text = "1 0 0:70 / /tank rw,relatime shared:1 - zfs tank rw,xattr";
        let nodev = NodevSet::parse("nodev\tzfs");
        let targets = select_mark_targets(&mounts(text), &nodev);
        assert_eq!(target_paths(&targets), vec!["/tank"]);
    }

    #[test]
    fn unparsable_majmin_lines_are_skipped() {
        let text = "1 0 bogus / /mnt/x rw,relatime shared:1 - ext4 /dev/sdd1 rw";
        let nodev = NodevSet::parse(REAL_FILESYSTEMS);
        assert!(select_mark_targets(&mounts(text), &nodev).is_empty());
    }

    #[test]
    fn base_fs_type_splits_on_the_first_dot_of_multiple() {
        // Even when the subtype itself contains dots, the base type is cut at the first one.
        // A mutation to `rsplit_once` would give "fuse.org.example" here and fail this assert.
        assert_eq!(base_fs_type("fuse.org.example.foo"), "fuse");
    }

    #[test]
    fn fallback_nodev_set_excludes_network_and_disk_backed_filesystems() {
        let nodev = NodevSet::fallback();
        assert!(nodev.contains("cifs"));
        assert!(nodev.contains("smb3"));
        assert!(nodev.contains("nfs"));
        assert!(nodev.contains("nfs4"));
        assert!(nodev.contains("tmpfs"));
        assert!(nodev.contains("proc"));
        assert!(nodev.contains("sysfs"));
        assert!(nodev.contains("overlay"));
        assert!(nodev.contains("fuse"));
        assert!(!nodev.contains("ext4"));
        assert!(!nodev.contains("btrfs"));
        assert!(!nodev.contains("squashfs"));
        assert!(!nodev.contains("fuseblk"));
    }
}
