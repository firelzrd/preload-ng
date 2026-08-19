# fanotify マウント監視の再構成 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** fanotify のマークをルート以外の全ローカルファイルシステムに広げ、起動後のマウント変化にも追従させる。

**Architecture:** `observation/fanotify_watcher.rs` を `observation/fanotify/` 4 ファイルに分割する。マウント選別はカーネルの `/proc/filesystems` nodev 分類を使う純関数に閉じ込め、マーク処理は専用スレッドに出して `/proc/self/mountinfo` の `POLLPRI` で差分適用する。ウォッチャ内のパスフィルタは削除し、フィルタは AdmissionPolicy のみという ADR の設計に戻す。

**Tech Stack:** Rust 2024 edition / nix 0.31.1 (fanotify, fs, poll) / procfs 0.18.0 / rustc-hash 2.1.1 / tracing 0.1.44

**Spec:** `docs/superpowers/specs/2026-08-18-fanotify-mount-monitoring-design.md`

## Global Constraints

- `#![forbid(unsafe_code)]` を全ファイル冒頭に置く。既存の `fanotify_watcher.rs` と `observation/mod.rs` に倣う。生の `libc` 呼び出しは禁止。`nix` の安全ラッパを使う。
- 公開 API を変えない。`FanotifyWatcher::try_new() -> Option<Arc<Self>>`、`drain(&self, time: u64) -> Vec<ObservationEvent>`、`Debug` 実装、`Drop` 実装のシグネチャは現状維持。`crates/cli/src/main.rs` と `crates/orchestrator/src/observation/procfs_scanner.rs` は Task 1 のモジュール名変更を除き無改修。
- 新しい依存クレートを追加しない。`crates/orchestrator/Cargo.toml` は変更しない。必要なものはすべて既存の依存で揃っている。
- **整形は触ったファイルだけに限定する。** ローカルの rustfmt 1.8.0 は pristine の master でも
  `cargo fmt --check --all` が失敗する（最終整形時とバージョンが違う）。`cargo fmt --all` を実行すると
  ワークスペース全体が再整形され、無関係な巨大差分が出る。必ず
  `rustfmt --edition 2024 <このタスクで触ったファイル>` の形で対象を明示すること。
- **clippy は「新規の警告を出さない」ことを確認する。** pristine の master でも
  `cargo clippy --all-targets --all-features` は `crates/orchestrator/src/math.rs` の
  `clippy::approx_constant`（deny 既定）で失敗し、他にも 7 件の既存警告がある。これらは本作業の
  スコープ外なので直さない。確認は
  `cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify'` のように
  自分が触ったパスで絞り、出力が空であることを見ること。
- **`cargo-nextest` はこの環境に入っていない。** テストは `cargo test --workspace` を使う。
- 純関数テストは `CAP_SYS_ADMIN` なしで通ること。fanotify を実際に叩くテストは権限がなければ skip する。GitHub Actions の ubuntu-latest は非 root。
- **このセッションでは `docs/superpowers/` 配下のスペックと計画書をコミットしない。** untracked のまま残す。各タスクの commit ステップでは `git add` にコード・テスト・設定ファイルのみを列挙する。
- ログレベルの方針: 運用者が対処できる失敗は `warn!`、内部状態は `debug!`、逐次的な詳細は `trace!`。エラーは必ず `?err` を添える。

---

## File Structure

| ファイル | 責務 |
|---|---|
| `crates/orchestrator/src/observation/fanotify/mod.rs` | `FanotifyWatcher`。fanotify グループの初期化、`/` の同期マーク、スレッド 2 本の生成と停止、`drain`。 |
| `crates/orchestrator/src/observation/fanotify/mountinfo.rs` | 選別の純関数群。デバイス番号の解析、mountinfo のエスケープ解除、nodev 分類、マーク候補の選別。fanotify に依存しない。 |
| `crates/orchestrator/src/observation/fanotify/marks.rs` | `MarkState`（純粋な差分計算）と `MountMarker`（mountinfo を監視して差分マークするスレッド）。 |
| `crates/orchestrator/src/observation/fanotify/reader.rs` | fanotify イベントループ。`EventBuffer`、`FileMeta`、オーバーフロー計上。 |
| `crates/orchestrator/tests/fanotify_integration.rs` | `CAP_SYS_ADMIN` がある環境でのみ走る統合テスト。 |
| `crates/orchestrator/src/observation/mod.rs` | モジュール宣言の変更のみ。 |
| `crates/config/src/system.rs` | `mapprefix` デフォルトへの `/run/media/`・`/run/mnt/` 追加。 |
| `docs/config.example.toml`, `README.md` | ドキュメント更新。 |

削除: `crates/orchestrator/src/observation/fanotify_watcher.rs`

---

### Task 1: モジュール分割（挙動不変のリファクタ）

既存の 251 行を 2 ファイルに割る。この時点では挙動を一切変えない。後続タスクの差分を読みやすくするための土台づくりで、レビュアはここで「挙動が変わっていないこと」だけを見ればよい。

**Files:**
- Rename: `crates/orchestrator/src/observation/fanotify_watcher.rs` → `crates/orchestrator/src/observation/fanotify/mod.rs`
- Create: `crates/orchestrator/src/observation/fanotify/reader.rs`
- Modify: `crates/orchestrator/src/observation/mod.rs:5`, `crates/orchestrator/src/observation/mod.rs:15`
- Modify: `crates/orchestrator/src/observation/procfs_scanner.rs:5`

**Interfaces:**
- Produces: `observation::fanotify::FanotifyWatcher`（`observation::FanotifyWatcher` として再エクスポート）。`reader.rs` は `pub(super) struct FileMeta { size: u64, device: u64, inode: u64 }`、`pub(super) struct EventBuffer { maps: FxHashMap<(Arc<Path>, Arc<Path>), FileMeta>, exes: FxHashMap<Arc<Path>, u32> }`、`pub(super) fn reader_loop(fan: Fanotify, buffer: Arc<Mutex<EventBuffer>>, stop: Arc<AtomicBool>)` を公開する。

- [ ] **Step 1: ファイルを移動する**

```bash
cd /home/user/Workspace/preload-ng
mkdir -p crates/orchestrator/src/observation/fanotify
git mv crates/orchestrator/src/observation/fanotify_watcher.rs \
       crates/orchestrator/src/observation/fanotify/mod.rs
```

- [ ] **Step 2: `reader.rs` を作り、イベントループと関連型を移す**

`crates/orchestrator/src/observation/fanotify/reader.rs` を新規作成し、`mod.rs` から次の要素を切り出して貼る。切り出すのは `SKIP_PREFIXES` 定数、`FileMeta` 構造体、`EventBuffer` 構造体、`FanotifyWatcher::reader_loop` の本体。`reader_loop` は `impl` から出して自由関数にする。

```rust
#![forbid(unsafe_code)]

use rustc_hash::FxHashMap;
use std::os::fd::AsRawFd;
use std::os::linux::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use nix::sys::fanotify::Fanotify;
use tracing::{trace, warn};

pub(super) const SKIP_PREFIXES: &[&str] = &[
    "/proc/",
    "/sys/",
    "/dev/",
    "/tmp/",
    "/run/",
    "/var/run/",
    "/var/lock/",
];

#[derive(Debug, Clone, Copy)]
pub(super) struct FileMeta {
    pub(super) size: u64,
    pub(super) device: u64,
    pub(super) inode: u64,
}

#[derive(Default)]
pub(super) struct EventBuffer {
    pub(super) maps: FxHashMap<(Arc<Path>, Arc<Path>), FileMeta>,
    pub(super) exes: FxHashMap<Arc<Path>, u32>,
}

pub(super) fn reader_loop(
    fan: Fanotify,
    buffer: Arc<Mutex<EventBuffer>>,
    stop: Arc<AtomicBool>,
) {
    // 既存 fanotify_watcher.rs:105-215 の本体をそのまま移植する。
    // `Self::` 参照はないので書き換え不要。
}
```

`reader_loop` の中身は移動前の実装をそのまま使う。この段階では一行も変更しない。

- [ ] **Step 3: `mod.rs` から移した要素を消し、`reader` を宣言する**

`mod.rs` の冒頭に `mod reader;` と `use reader::{EventBuffer, FileMeta, reader_loop};` を足す。`SKIP_PREFIXES`・`FileMeta`・`EventBuffer`・`reader_loop` の定義を削除する。スレッド生成箇所（旧 `fanotify_watcher.rs:78`）を `Self::reader_loop(fan, buffer, stop)` から `reader_loop(fan, buffer, stop)` に書き換える。不要になった `use` を整理する（`AsRawFd`、`MetadataExt`、`FxHashMap` は `reader.rs` に移ったので `mod.rs` からは消える）。

- [ ] **Step 4: モジュール宣言を更新する**

`crates/orchestrator/src/observation/mod.rs` の 5 行目と 15 行目:

```rust
pub mod fanotify;
```

```rust
pub use fanotify::FanotifyWatcher;
```

`crates/orchestrator/src/observation/procfs_scanner.rs:5`:

```rust
use crate::observation::fanotify::FanotifyWatcher;
```

- [ ] **Step 5: ビルドと既存テストが通ることを確認する**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo '新規警告なし'
cargo test --workspace
```

期待: clippy に新規警告なし。既存テストが全件 PASS。

- [ ] **Step 6: コミット**

```bash
git add crates/orchestrator/src/observation/
git commit -m "refactor: split fanotify watcher into fanotify/{mod,reader}.rs"
```

---

### Task 2: mountinfo.rs — デバイス番号の解析とパスのエスケープ解除

純関数だけの新規ファイル。fanotify にも `Fanotify` 型にも依存しない。

**Files:**
- Create: `crates/orchestrator/src/observation/fanotify/mountinfo.rs`
- Modify: `crates/orchestrator/src/observation/fanotify/mod.rs`（`mod mountinfo;` の追加のみ）

**Interfaces:**
- Produces: `pub(super) struct DevId { pub(super) major: u64, pub(super) dev: u64 }`、`pub(super) fn parse_majmin(majmin: &str) -> Option<DevId>`、`pub(super) fn decode_mount_path(path: &Path) -> PathBuf`

- [ ] **Step 1: 失敗するテストを書く**

`crates/orchestrator/src/observation/fanotify/mountinfo.rs` を新規作成し、まずテストだけを書く。

```rust
#![forbid(unsafe_code)]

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
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\04")), Path::new("/mnt/a\\04"));
        // 8 進数でない
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\x41")), Path::new("/mnt/a\\x41"));
        // 8 と 9 は 8 進数の桁ではない
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\089")), Path::new("/mnt/a\\089"));
        // 0o400 以上は 1 バイトに収まらないので非エスケープ扱い
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\777")), Path::new("/mnt/a\\777"));
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\400")), Path::new("/mnt/a\\400"));
        // 0o377 は境界の内側
        assert_eq!(decode_mount_path(Path::new("/mnt/a\\377")).as_os_str().len(), 7);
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
```

- [ ] **Step 2: テストが失敗することを確認する**

`mod.rs` に `mod mountinfo;` を足してから実行する。

```bash
cargo test -p orchestrator mountinfo 2>&1 | tail -20
```

期待: `cannot find function 'parse_majmin' in this scope` などのコンパイルエラー。

- [ ] **Step 3: 実装を書く**

`mountinfo.rs` のテストモジュールの上に置く。

```rust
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
```

- [ ] **Step 4: テストが通ることを確認する**

```bash
cargo test -p orchestrator mountinfo
```

期待: 7 件すべて PASS。

- [ ] **Step 5: フォーマットと lint**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo '新規警告なし'
```

期待: 新規警告なし。

- [ ] **Step 6: コミット**

```bash
git add crates/orchestrator/src/observation/fanotify/
git commit -m "feat(fanotify): add mountinfo device parsing and path unescaping"
```

---

### Task 3: mountinfo.rs — nodev 分類とマーク候補の選別

選別ポリシーの本体。ここが本計画でいちばんテスト価値が高い。

**Files:**
- Modify: `crates/orchestrator/src/observation/fanotify/mountinfo.rs`

**Interfaces:**
- Consumes: Task 2 の `parse_majmin`、`decode_mount_path`、`DevId`
- Produces: `pub(super) struct NodevSet`（`parse(&str) -> Self`、`from_proc() -> Self`、`contains(&self, &str) -> bool`）、`pub(super) struct MarkTarget { pub(super) mount_point: PathBuf, pub(super) expected_dev: u64, pub(super) fs_type: String }`、`pub(super) fn select_mark_targets(mounts: &[MountInfo], nodev: &NodevSet) -> Vec<MarkTarget>`

- [ ] **Step 1: 失敗するテストを書く**

`mountinfo.rs` の `mod tests` に追記する。フィクスチャは実機の `/proc/self/mountinfo` から採取した実物（CIFS のホスト名と資格情報のみ差し替え済み）。

```rust
    /// 実機から採取した mountinfo。ext4 ルート、EFI、外付け NTFS、snap の
    /// squashfs、CIFS、FUSE、疑似ファイルシステムを含む。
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
1637 30 8:2 / /media/user/ボリューム rw,nosuid,nodev,relatime shared:818 - ntfs3 /dev/sda2 rw,uid=1000,windows_names";

    /// 実機の /proc/filesystems から採取した抜粋。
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
        assert!(!NodevSet::parse("").contains("tmpfs"));
        assert!(!NodevSet::parse("nodev").contains("tmpfs"));
        assert!(!NodevSet::parse("\n\n").contains("tmpfs"));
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
                "/media/user/ボリューム",
            ]
        );
    }

    #[test]
    fn root_is_marked_even_when_its_filesystem_is_excluded() {
        // コンテナや Live ISO のように / が overlay の構成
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
    }

    #[test]
    fn btrfs_subvolumes_each_produce_a_target() {
        // btrfs はサブボリュームごとに匿名デバイスを持つ。superblock は 1 つなので
        // 重複マークになるが FAN_MARK_ADD は冪等であり実害はない。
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
```

`mod tests` の `use super::*;` に加えて `use procfs::process::MountInfo;` を足す。

- [ ] **Step 2: テストが失敗することを確認する**

```bash
cargo test -p orchestrator mountinfo 2>&1 | tail -20
```

期待: `cannot find type 'NodevSet' in this scope` などのコンパイルエラー。

- [ ] **Step 3: 実装を書く**

`mountinfo.rs` に追記する。

```rust
use procfs::process::MountInfo;
use rustc_hash::FxHashSet;
use tracing::warn;

/// `/proc/filesystems` を読めなかったときに使う nodev 集合。
///
/// 空集合にすると疑似ファイルシステムまでマークしてしまい、イベントが溢れる。
/// 取りこぼしがあると同じ失敗モードを部分的に再現するため、ネットワーク FS
/// (`cifs`/`smb3`/`nfs`/`nfs4`) は特に落とさないこと。
const FALLBACK_NODEV: &[&str] = &[
    "autofs", "bdev", "binfmt_misc", "bpf", "cgroup", "cgroup2", "cifs", "configfs", "debugfs",
    "devpts", "devtmpfs", "ecryptfs", "efivarfs", "fuse", "fusectl", "hugetlbfs", "mqueue", "nfs",
    "nfs4", "overlay", "pipefs", "proc", "pstore", "ramfs", "resctrl", "securityfs", "smb3",
    "sockfs", "sysfs", "tmpfs", "tracefs",
];

/// nodev 登録だが実デバイス裏付けを持つため常にマークするファイルシステム。
///
/// zfs はデータセットごとに匿名デバイスを使うため、nodev 登録だった場合に
/// 2 つのルールの両方から漏れる。実機で nodev でないことが確認できたら
/// この定数は無害な no-op になる。
const ALWAYS_MARK_FS: &[&str] = &["zfs"];

/// `/proc/filesystems` が nodev と分類したファイルシステム名の集合。
#[derive(Debug, Clone, Default)]
pub(super) struct NodevSet(FxHashSet<String>);

impl NodevSet {
    /// `/proc/filesystems` の内容を解析する。各行は `nodev\t<name>` か `\t<name>`。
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

    pub(super) fn from_proc() -> Self {
        match std::fs::read_to_string("/proc/filesystems") {
            Ok(contents) => Self::parse(&contents),
            Err(err) => {
                warn!(?err, "failed to read /proc/filesystems; using fallback nodev list");
                Self(FALLBACK_NODEV.iter().map(|s| (*s).to_owned()).collect())
            }
        }
    }

    pub(super) fn contains(&self, fs_type: &str) -> bool {
        self.0.contains(fs_type)
    }
}

/// fanotify のマークを張る対象のマウント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MarkTarget {
    pub(super) mount_point: PathBuf,
    pub(super) expected_dev: u64,
    pub(super) fs_type: String,
}

/// `fuse.ntfs-3g` のようなサブタイプ付き表記からベース型を取り出す。
fn base_fs_type(fs_type: &str) -> &str {
    fs_type.split_once('.').map_or(fs_type, |(base, _)| base)
}

/// マークすべきマウントを選ぶ。
///
/// 判定は 2 つのルールと 1 つの例外からなる。
///
/// 1. ベース型が `/proc/filesystems` で nodev でなければマークする。btrfs のように
///    匿名デバイスを使う実ディスク上のファイルシステムがこれで残る。
/// 2. メジャー番号が 0 でなければマークする。`fuse.ntfs-3g` のようにベース型が
///    nodev でも実ブロックデバイスの裏付けがあるものがこれで残る。
/// 3. `/` を支えるファイルシステムは判定結果によらず必ずマークする。コンテナや
///    Live ISO で `/` が overlay の場合に fanotify が丸ごと無効化されるのを防ぐ。
pub(super) fn select_mark_targets(mounts: &[MountInfo], nodev: &NodevSet) -> Vec<MarkTarget> {
    let mut targets = Vec::new();

    for mount in mounts {
        let Some(dev) = parse_majmin(&mount.majmin) else {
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
```

- [ ] **Step 4: テストが通ることを確認する**

```bash
cargo test -p orchestrator mountinfo
```

期待: Task 2 の 7 件と合わせて 16 件が PASS。

- [ ] **Step 5: フォーマットと lint**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo '新規警告なし'
```

- [ ] **Step 6: コミット**

```bash
git add crates/orchestrator/src/observation/fanotify/mountinfo.rs
git commit -m "feat(fanotify): select mark targets from kernel nodev classification"
```

---

### Task 4: marks.rs — MarkState（純粋な差分計算）

マーカースレッドの状態機械だけを先に切り出してテストする。fanotify にも I/O にも触れない。

**Files:**
- Create: `crates/orchestrator/src/observation/fanotify/marks.rs`
- Modify: `crates/orchestrator/src/observation/fanotify/mod.rs`（`mod marks;` の追加のみ）

**Interfaces:**
- Consumes: Task 3 の `MarkTarget`
- Produces: `pub(super) struct MarkState`（`Default`、`pending<'a>(&self, &'a [MarkTarget]) -> Vec<&'a MarkTarget>`、`record_marked(&mut self, u64)`、`record_failed(&mut self, u64)`、`retain_present(&mut self, &[MarkTarget])`、`marked_count(&self) -> usize`）

- [ ] **Step 1: 失敗するテストを書く**

```rust
#![forbid(unsafe_code)]

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn target(path: &str, dev: u64) -> MarkTarget {
        MarkTarget {
            mount_point: PathBuf::from(path),
            expected_dev: dev,
            fs_type: "ext4".to_owned(),
        }
    }

    #[test]
    fn all_targets_are_pending_initially() {
        let state = MarkState::default();
        let targets = vec![target("/", 1), target("/home", 2)];
        assert_eq!(state.pending(&targets).len(), 2);
    }

    #[test]
    fn marked_targets_are_not_pending_again() {
        let mut state = MarkState::default();
        let targets = vec![target("/", 1), target("/home", 2)];
        state.record_marked(1);
        let pending = state.pending(&targets);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expected_dev, 2);
        assert_eq!(state.marked_count(), 1);
    }

    #[test]
    fn failed_targets_are_not_retried() {
        let mut state = MarkState::default();
        let targets = vec![target("/mnt/hung", 3)];
        state.record_failed(3);
        assert!(state.pending(&targets).is_empty());
        assert_eq!(state.marked_count(), 0);
    }

    #[test]
    fn unmounted_devices_are_forgotten_so_remounts_are_marked_again() {
        let mut state = MarkState::default();
        state.record_marked(1);
        state.record_failed(3);

        // /home と /mnt/hung が消えた状態で列挙された
        let after_unmount = vec![target("/", 1)];
        state.retain_present(&after_unmount);
        assert_eq!(state.marked_count(), 1);

        // 挿し直された。失敗記録が消えているので再試行される
        let after_remount = vec![target("/", 1), target("/mnt/hung", 3)];
        let pending = state.pending(&after_remount);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expected_dev, 3);
    }

    #[test]
    fn retain_present_drops_marked_devices_that_disappeared() {
        let mut state = MarkState::default();
        state.record_marked(1);
        state.record_marked(2);
        state.retain_present(&[target("/", 1)]);
        assert_eq!(state.marked_count(), 1);
        // 2 が消えたので、再登場したら再びマーク対象になる
        assert_eq!(state.pending(&[target("/home", 2)]).len(), 1);
    }
}
```

- [ ] **Step 2: テストが失敗することを確認する**

`mod.rs` に `mod marks;` を足してから実行する。

```bash
cargo test -p orchestrator marks 2>&1 | tail -20
```

期待: `cannot find type 'MarkState' in this scope`。

- [ ] **Step 3: 実装を書く**

```rust
use super::mountinfo::MarkTarget;
use rustc_hash::FxHashSet;

/// マーカースレッドが持つ状態。キーはすべて mountinfo の `major:minor` から
/// 求めたデバイス番号。open に失敗した場合は `st_dev` が得られないため、
/// `fstat` の結果ではなくこちらをキーにする必要がある。
#[derive(Debug, Default)]
pub(super) struct MarkState {
    marked: FxHashSet<u64>,
    attempted: FxHashSet<u64>,
}

impl MarkState {
    /// まだマークも失敗もしていないターゲットを返す。
    ///
    /// open の前に絞り込むことで、マウント変化のたびに全マウントを開き直さずに済む。
    pub(super) fn pending<'a>(&self, targets: &'a [MarkTarget]) -> Vec<&'a MarkTarget> {
        targets
            .iter()
            .filter(|target| {
                !self.marked.contains(&target.expected_dev)
                    && !self.attempted.contains(&target.expected_dev)
            })
            .collect()
    }

    pub(super) fn record_marked(&mut self, dev: u64) {
        self.marked.insert(dev);
    }

    pub(super) fn record_failed(&mut self, dev: u64) {
        self.attempted.insert(dev);
    }

    /// 現在マウントされていないデバイスの記録を捨てる。
    ///
    /// アンマウントで superblock は破棄されマークも消えるので、記録を残したままだと
    /// 挿し直したデバイスが二度とマークされない。失敗記録についても同様で、
    /// 一時的な失敗が恒久的な除外にならないようにする。
    pub(super) fn retain_present(&mut self, targets: &[MarkTarget]) {
        let present: FxHashSet<u64> = targets.iter().map(|t| t.expected_dev).collect();
        self.marked.retain(|dev| present.contains(dev));
        self.attempted.retain(|dev| present.contains(dev));
    }

    pub(super) fn marked_count(&self) -> usize {
        self.marked.len()
    }
}
```

- [ ] **Step 4: テストが通ることを確認する**

```bash
cargo test -p orchestrator marks
```

期待: 5 件 PASS。

- [ ] **Step 5: コミット**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
git add crates/orchestrator/src/observation/fanotify/
git commit -m "feat(fanotify): add MarkState diff tracking for mount marks"
```

---

### Task 5: marks.rs — MountMarker スレッド

実際の open・fstat・mark と、`/proc/self/mountinfo` の `POLLPRI` 監視。

**Files:**
- Modify: `crates/orchestrator/src/observation/fanotify/marks.rs`

**Interfaces:**
- Consumes: Task 3 の `NodevSet`・`select_mark_targets`・`MarkTarget`、Task 4 の `MarkState`
- Produces: `pub(super) enum MarkOutcome { Marked, OverMounted, Failed(Errno) }`、`pub(super) fn mark_one(fan: &Fanotify, target: &MarkTarget, use_o_path: &mut bool) -> MarkOutcome`、`pub(super) fn marker_loop(fan: Arc<Fanotify>, stop: Arc<AtomicBool>)`

- [ ] **Step 1: 実装を書く**

`marks.rs` に追記する。単体テストは書かない。`fanotify_mark` と実マウントポイントを要するため、検証は Task 8 の統合テストで行う。

```rust
use super::mountinfo::{NodevSet, select_mark_targets};
use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::fanotify::{Fanotify, MarkFlags, MaskFlags};
use nix::sys::stat::{Mode, fstat};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, trace, warn};

/// 停止フラグを見るための poll タイムアウト。
const POLL_TIMEOUT_MS: u16 = 500;
/// 列挙の最短間隔。新規オープン直後の POLLPRI が立ち続けても busy loop にしない。
const MIN_ENUMERATE_INTERVAL: Duration = Duration::from_secs(1);

/// マウントポイントを開く。
///
/// `O_PATH` はファイルシステムの open ハンドラを起動しないため、応答しない FUSE や
/// 死んだトランスポート上のファイルシステムでもブロックしない。カーネルが
/// `fanotify_mark` の dirfd に `O_PATH` を受理しない場合は呼び出し側が
/// `O_RDONLY` に切り替える。
fn open_mount(mount_point: &Path, use_o_path: bool) -> nix::Result<OwnedFd> {
    let mut flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    flags |= if use_o_path {
        OFlag::O_PATH
    } else {
        OFlag::O_RDONLY
    };
    open(mount_point, flags, Mode::empty())
}

/// 1 つのマウントにマークを張った結果。
///
/// over-mount を `Errno` で表すと本物の errno と区別がつかなくなるため、
/// 独立したバリアントにする。`OverMounted` は失敗として記録せず、覆いが外れたら
/// 次の列挙で再試行される。
#[derive(Debug)]
pub(super) enum MarkOutcome {
    Marked,
    OverMounted,
    Failed(Errno),
}

/// 1 つのマウントに `FAN_MARK_FILESYSTEM` を張る。
///
/// `use_o_path` は呼び出し間で持ち回る。`O_PATH` の dirfd が拒否されたら一度だけ
/// `O_RDONLY` に落として再試行し、以降はフラグを寝かせたままにする。
pub(super) fn mark_one(
    fan: &Fanotify,
    target: &MarkTarget,
    use_o_path: &mut bool,
) -> MarkOutcome {
    loop {
        let fd = match open_mount(&target.mount_point, *use_o_path) {
            Ok(fd) => fd,
            Err(err) => return MarkOutcome::Failed(err),
        };

        let stat = match fstat(fd.as_fd()) {
            Ok(stat) => stat,
            Err(err) => return MarkOutcome::Failed(err),
        };
        if stat.st_dev != target.expected_dev {
            // この地点は別のマウントに覆われていて、意図した superblock を開けていない。
            // 覆っている側は自分の mountinfo 行で処理される。
            trace!(
                path = %target.mount_point.display(),
                expected = target.expected_dev,
                actual = stat.st_dev,
                "mount point is over-mounted; skipping"
            );
            return MarkOutcome::OverMounted;
        }

        match fan.mark(
            MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
            MaskFlags::FAN_OPEN,
            fd.as_fd(),
            None::<&Path>,
        ) {
            Ok(()) => return MarkOutcome::Marked,
            Err(Errno::EBADF | Errno::EINVAL) if *use_o_path => {
                debug!("fanotify_mark rejected an O_PATH descriptor; falling back to O_RDONLY");
                *use_o_path = false;
                continue;
            }
            Err(err) => return MarkOutcome::Failed(err),
        }
    }
}

/// mountinfo を監視し、新しく現れたファイルシステムにマークを張り続ける。
pub(super) fn marker_loop(fan: Arc<Fanotify>, stop: Arc<AtomicBool>) {
    let notify_fd = match open(
        Path::new("/proc/self/mountinfo"),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            warn!(?err, "failed to open /proc/self/mountinfo; mount marks will not follow changes");
            return;
        }
    };

    let nodev = NodevSet::from_proc();
    let mut state = MarkState::default();
    let mut use_o_path = true;
    let mut first_pass = true;
    let mut last_enumerate: Option<Instant> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let due = last_enumerate.is_none_or(|at| at.elapsed() >= MIN_ENUMERATE_INTERVAL);
        if due {
            enumerate_and_mark(&fan, &nodev, &mut state, &mut use_o_path, first_pass);
            first_pass = false;
            last_enumerate = Some(Instant::now());
        }

        let mut poll_fds = [PollFd::new(
            notify_fd.as_fd(),
            PollFlags::POLLPRI | PollFlags::POLLERR,
        )];
        let _ = poll(&mut poll_fds, PollTimeout::from(POLL_TIMEOUT_MS));
    }

    trace!("fanotify mount marker loop exited");
}

fn enumerate_and_mark(
    fan: &Fanotify,
    nodev: &NodevSet,
    state: &mut MarkState,
    use_o_path: &mut bool,
    first_pass: bool,
) {
    let mounts = match procfs::process::Process::myself().and_then(|p| p.mountinfo()) {
        Ok(mounts) => mounts,
        Err(err) => {
            warn!(?err, "failed to enumerate mountpoints for fanotify");
            return;
        }
    };

    let targets = select_mark_targets(&mounts.0, nodev);
    state.retain_present(&targets);

    let pending: Vec<MarkTarget> = state.pending(&targets).into_iter().cloned().collect();
    let mut added = 0usize;
    let mut failed = 0usize;

    for target in &pending {
        match mark_one(fan, target, use_o_path) {
            MarkOutcome::Marked => {
                state.record_marked(target.expected_dev);
                added += 1;
                debug!(
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "fanotify filesystem mark added"
                );
            }
            MarkOutcome::OverMounted => {
                // 記録しないので、覆いが外れたら次の列挙で再試行される。
            }
            // 権限不足とマーク上限は運用者が対処できるので warn に上げる。
            // これが「外付けドライブが prefetch されない」という報告への唯一の手がかりになる。
            MarkOutcome::Failed(err @ (Errno::EPERM | Errno::ENOSPC)) => {
                state.record_failed(target.expected_dev);
                failed += 1;
                warn!(
                    ?err,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
            MarkOutcome::Failed(err) => {
                state.record_failed(target.expected_dev);
                failed += 1;
                debug!(
                    ?err,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
        }
    }

    if first_pass || added > 0 || failed > 0 {
        info!(
            targets = state.marked_count(),
            added, failed, "fanotify filesystem marks updated"
        );
    }
}
```

`MarkTarget` を `pending` から取り出す際にクローンしているのは、`state.pending()` が返す借用と `state.record_marked()` の可変借用が衝突するため。ターゲット数は多くて数十なので実害はない。

- [ ] **Step 2: ビルドと lint が通ることを確認する**

```bash
cargo fmt --all
cargo clippy --all-targets --all-features 2>&1 | tail -20
```

期待: 新規警告なし。`is_none_or` は Rust 1.82 以降で安定。ツールチェーンが古い場合は `last_enumerate.map_or(true, |at| at.elapsed() >= MIN_ENUMERATE_INTERVAL)` に置き換える。

- [ ] **Step 3: 既存テストが壊れていないことを確認する**

```bash
cargo test --workspace
```

- [ ] **Step 4: コミット**

```bash
git add crates/orchestrator/src/observation/fanotify/marks.rs
git commit -m "feat(fanotify): mark all disk-backed mounts and follow mount changes"
```

---

### Task 6: mod.rs の再構成と reader.rs の堅牢化

`/` の同期マーク、`FAN_UNLIMITED_QUEUE`、スレッド 2 本の生成と停止、そしてイベントループの堅牢化。

この 2 つは分けられない。`reader_loop` のシグネチャ変更（`Arc<Fanotify>` と `overflows` の追加）は 呼び出し側と定義側の両方を同時に変える必要があり、片方だけではビルドが通らない。

**Files:**
- Modify: `crates/orchestrator/src/observation/fanotify/mod.rs`
- Modify: `crates/orchestrator/src/observation/fanotify/reader.rs`

**Interfaces:**
- Consumes: Task 5 の `marker_loop`
- Produces: `FanotifyWatcher { buffer: Arc<Mutex<EventBuffer>>, overflows: Arc<AtomicU64>, stop: Arc<AtomicBool>, handles: Vec<JoinHandle<()>> }`、`pub(super) fn reader_loop(fan: Arc<Fanotify>, buffer: Arc<Mutex<EventBuffer>>, overflows: Arc<AtomicU64>, stop: Arc<AtomicBool>)`

- [ ] **Step 1: 構造体とフィールドを書き換える**

`handle: Option<JoinHandle<()>>` を `handles: Vec<JoinHandle<()>>` に変える。オーバーフローカウンタを足す。

```rust
pub struct FanotifyWatcher {
    buffer: Arc<Mutex<EventBuffer>>,
    overflows: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}
```

`use` に `std::sync::atomic::AtomicU64` を足す。

- [ ] **Step 2: `try_new` を書き換える**

```rust
    pub fn try_new() -> Option<Arc<Self>> {
        let fan = match Fanotify::init(
            InitFlags::FAN_CLOEXEC
                | InitFlags::FAN_CLASS_NOTIF
                | InitFlags::FAN_NONBLOCK
                | InitFlags::FAN_UNLIMITED_QUEUE,
            EventFFlags::O_RDONLY | EventFFlags::O_CLOEXEC | EventFFlags::O_LARGEFILE,
        ) {
            Ok(f) => f,
            Err(err) => {
                warn!(?err, "fanotify init failed (need CAP_SYS_ADMIN)");
                return None;
            }
        };

        // ルートだけは同期でマークする。ルートは必ず応答するのでハングの心配がなく、
        // 「マークできなければ fanotify は使えない」という判定をここで下せる。
        // それ以外のマウントはマーカースレッドが担当するので、応答しないファイル
        // システムがデーモンの起動をブロックすることはない。
        if let Err(err) = mark_root(&fan) {
            warn!(?err, "fanotify mark on / failed");
            return None;
        }

        let fan = Arc::new(fan);
        let buffer = Arc::new(Mutex::new(EventBuffer::default()));
        let overflows = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(2);

        match std::thread::Builder::new()
            .name("fanotify-reader".into())
            .spawn({
                let fan = Arc::clone(&fan);
                let buffer = Arc::clone(&buffer);
                let overflows = Arc::clone(&overflows);
                let stop = Arc::clone(&stop);
                move || reader_loop(fan, buffer, overflows, stop)
            }) {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                warn!(?err, "failed to spawn fanotify reader thread");
                return None;
            }
        }

        match std::thread::Builder::new()
            .name("fanotify-marks".into())
            .spawn({
                let fan = Arc::clone(&fan);
                let stop = Arc::clone(&stop);
                move || marker_loop(fan, stop)
            }) {
            // handles には積まない（detach）。理由は下の Drop の項を参照。
            Ok(_handle) => {}
            Err(err) => {
                // ルートはマーク済みなので、監視自体は縮退して継続できる。
                warn!(?err, "failed to spawn fanotify mount marker thread; only / is monitored");
            }
        }

        info!("fanotify watcher started");
        Some(Arc::new(Self {
            buffer,
            overflows,
            stop,
            handles,
        }))
    }

    /// `/` を支える superblock にマークを張る。
    fn mark_root(fan: &Fanotify) -> Result<(), nix::errno::Errno> {
        let root = nix::fcntl::open(
            std::path::Path::new("/"),
            nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )?;
        fan.mark(
            MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
            MaskFlags::FAN_OPEN,
            root.as_fd(),
            None::<&Path>,
        )
    }
```

`mark_root` は `impl FanotifyWatcher` の中に置き、呼び出しは `Self::mark_root(&fan)` にする。`use std::os::fd::AsFd;` を足す。

- [ ] **Step 3: `drain` にオーバーフロー報告を足す**

`drain` の先頭に挿入する。

```rust
        let dropped = self.overflows.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            warn!(
                dropped,
                "fanotify event queue overflowed; some file opens were not observed"
            );
        }
```

- [ ] **Step 4: `Drop` と `Debug` を複数スレッドに対応させる**

`handles` はリーダースレッドのぶんだけを保持し、**マーカースレッドのハンドルは保持しない（detach する）**。応答しない FUSE 上で `fstat` がブロックした場合にマーカースレッドが D state で停止しうるため、これを join するとシャットダウンが完了しなくなる。リーダースレッドは `poll` で必ず起きるので join して問題ない。

```rust
impl Drop for FanotifyWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // マーカースレッドは join しない。応答しないファイルシステム上で
        // fstat がブロックした場合に、シャットダウンが完了しなくなるため。
        // 停止フラグは見ているので、ブロックが解ければ自力で終了する。
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}
```

`Debug` 実装の `.field("active", &!self.stop.load(Ordering::Relaxed))` の後に `.field("joinable_threads", &self.handles.len())` を足す。マーカースレッドは detach するのでここには現れない。

- [ ] **Step 5: シグネチャを変え、`SKIP_PREFIXES` を削除する**

`SKIP_PREFIXES` 定数と、それを使う次のブロックを丸ごと削除する。

```rust
                // Skip virtual/temp filesystems.
                let path_str = match file_path.to_str() {
                    Some(s) => s,
                    None => continue,
                };
                if SKIP_PREFIXES.iter().any(|prefix| path_str.starts_with(prefix)) {
                    continue;
                }
```

疑似ファイルシステムは Task 3 の選別でそもそもマークされないため、イベント自体が発生しない。フィルタは `docs/ADR.md:49-53` のとおり AdmissionPolicy だけが持つ。

- [ ] **Step 6: `(deleted)` サフィックスを除去する**

削除したブロックの位置に置く。判定は `procfs_scanner.rs:70` と同じ。

```rust
                // ADR の Observation 契約: パスは sanitize 済みであること。
                // procfs_scanner.rs:70 と同じ判定を使う。
                if file_path.to_string_lossy().contains("(deleted)") {
                    continue;
                }
```

- [ ] **Step 7: パスベースの metadata を fd ベースの fstat に置き換える**

```rust
                // Only regular files with nonzero size.
                // fd から直接 stat する。パスを開き直さないので TOCTOU がなく、
                // パス解決の syscall も減る。
                let stat = match nix::sys::stat::fstat(fd) {
                    Ok(stat) => stat,
                    Err(_) => continue,
                };
                if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_size <= 0 {
                    continue;
                }
                let file_meta = FileMeta {
                    size: stat.st_size as u64,
                    device: stat.st_dev,
                    inode: stat.st_ino,
                };
```

`std::os::linux::fs::MetadataExt` の `use` を削除し、`libc` は既に直接依存にあるのでそのまま使える。`stat.st_size <= 0` を確認済みなので `as u64` は安全。

- [ ] **Step 8: オーバーフローを計上する**

```rust
                let Some(fd) = event.fd() else {
                    overflows.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
```

- [ ] **Step 9: `Arc<Fanotify>` に対応させる**

`fan.read_events()` と `fan.as_fd()` は `&self` を取るので、`fan: Arc<Fanotify>` でもそのまま動く。関数シグネチャと `use std::sync::atomic::AtomicU64;` を更新する。

- [ ] **Step 10: ビルドとテストが通ることを確認する**

```bash
rustfmt --edition 2024 crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify' || echo '新規警告なし'
cargo test --workspace
```

期待: 新規警告なし、既存テスト全件 PASS。ここで初めて `reader_loop` の呼び出し側と定義側が揃うので、Step 1 から Step 9 の途中でビルドが通らないのは想定どおり。

- [ ] **Step 11: コミット**

```bash
git add crates/orchestrator/src/observation/fanotify/
git commit -m "feat(fanotify): run marker thread, stat by fd, count queue overflows"
```

---

### Task 7: 設定とドキュメント

PR #1 から採用できる部分。`accept_path` は最長プレフィックス一致なので（`crates/orchestrator/src/observation/admission.rs:89-109`）、`"!/run/"`（6 文字）に対して `"/run/media/"`（11 文字）が勝ち、意図どおり許可側に倒れる。

**Files:**
- Modify: `crates/config/src/system.rs:66-71`
- Modify: `crates/orchestrator/src/observation/admission.rs`（テスト追加）
- Modify: `docs/config.example.toml:32`
- Modify: `README.md:26`

- [ ] **Step 1: 失敗するテストを書く**

`crates/orchestrator/src/observation/admission.rs` の `mod tests` に追記する。

```rust
    #[test]
    fn default_policy_allows_desktop_media_mounts_under_run() {
        let config = Config::default();
        let policy = DefaultAdmissionPolicy::new(&config);

        // udisks2 は Arch/Fedora 系で /run/media/$USER/ を使う。
        // "!/run/" より "/run/media/" のほうが長いので許可側が勝つ。
        assert!(policy.allow_map(Path::new("/run/media/user/library/game.so")));
        assert!(policy.allow_map(Path::new("/run/mnt/library/game.so")));
        // Debian/Ubuntu 系の /media/$USER/ は既定の "/" に拾われる。
        assert!(policy.allow_map(Path::new("/media/user/library/game.so")));
        // /run 配下のそれ以外は従来どおり拒否。
        assert!(!policy.allow_map(Path::new("/run/user/1000/bus")));
        assert!(!policy.allow_map(Path::new("/run/systemd/units/x")));
    }
```

- [ ] **Step 2: テストが失敗することを確認する**

```bash
cargo test -p orchestrator default_policy_allows_desktop_media_mounts_under_run
```

期待: `/run/media/...` と `/run/mnt/...` の assert で FAIL。

- [ ] **Step 3: デフォルト設定を変える**

`crates/config/src/system.rs` の `mapprefix` デフォルト、`"!/run/".into(),` の直後に挿入する。

```rust
                "/run/media/".into(),
                "/run/mnt/".into(),
```

- [ ] **Step 4: テストが通ることを確認する**

```bash
cargo test --workspace
```

- [ ] **Step 5: ドキュメントを更新する**

`docs/config.example.toml:32`:

```toml
mapprefix = ["!/proc/", "!/sys/", "!/dev/", "!/tmp/", "!/run/", "/run/media/", "/run/mnt/", "/"]
```

`README.md` の fanotify の項目（26 行目）の直後に 1 行足す。

```markdown
- **Mounted filesystem monitoring**: `FAN_MARK_FILESYSTEM` covers a single superblock, so watching only `/` misses separate game drives, external disks, and snap packages. The watcher now marks every disk-backed filesystem, using the kernel's own `nodev` classification from `/proc/filesystems` to skip pseudo and network filesystems. It follows `/proc/self/mountinfo` so drives plugged in after startup are picked up without a restart. Desktop mounts under `/run/media/` and `/run/mnt/` are admitted by default.
```

- [ ] **Step 6: コミット**

```bash
git add crates/config/src/system.rs \
        crates/orchestrator/src/observation/admission.rs \
        docs/config.example.toml README.md
git commit -m "feat(config): admit desktop media mounts under /run"
```

---

### Task 8: 統合テストと実機検証

`CAP_SYS_ADMIN` がなければ skip する統合テスト。あわせてスペックのスパイク項目を実機で潰す。

**Files:**
- Create: `crates/orchestrator/tests/fanotify_integration.rs`

- [ ] **Step 1: 統合テストを書く**

```rust
#![forbid(unsafe_code)]

use orchestrator::observation::FanotifyWatcher;

/// このプロセスが CAP_SYS_ADMIN を持つか調べる。
///
/// `/proc/self/status` の `CapEff` は 16 進のビットマスク。CAP_SYS_ADMIN は 21 番目。
fn has_cap_sys_admin() -> bool {
    const CAP_SYS_ADMIN: u32 = 21;
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
        .is_some_and(|caps| caps & (1 << CAP_SYS_ADMIN) != 0)
}

/// `#[ignore]` を付けているのは、非特権環境で早期 return させると「何も検証して
/// いないのに PASS」になり、CI の緑が実態を表さなくなるため。明示的に
/// `--ignored` を指定したときだけ走り、権限がなければはっきり失敗する。
#[test]
#[ignore = "requires CAP_SYS_ADMIN; run with: sudo -E cargo test -- --ignored"]
fn fanotify_watcher_starts_and_observes_file_opens() {
    assert!(
        has_cap_sys_admin(),
        "this test requires CAP_SYS_ADMIN; run it under sudo"
    );

    let watcher = FanotifyWatcher::try_new().expect("fanotify watcher should start as root");

    // マーカースレッドの初回列挙とマウント走査が終わるのを待つ。
    std::thread::sleep(std::time::Duration::from_secs(2));

    // 自分以外のプロセスの open を観測する必要があるので、子プロセスに読ませる。
    let status = std::process::Command::new("/bin/cat")
        .arg("/proc/version")
        .stdout(std::process::Stdio::null())
        .status()
        .expect("spawn cat");
    assert!(status.success());

    std::thread::sleep(std::time::Duration::from_millis(500));

    let events = watcher.drain(0);
    assert!(
        !events.is_empty(),
        "expected fanotify to observe at least one file open"
    );
}

#[test]
#[ignore = "requires CAP_SYS_ADMIN; run with: sudo -E cargo test -- --ignored"]
fn watcher_reports_joinable_thread_count_in_debug() {
    assert!(
        has_cap_sys_admin(),
        "this test requires CAP_SYS_ADMIN; run it under sudo"
    );
    let watcher = FanotifyWatcher::try_new().expect("fanotify watcher should start as root");
    let rendered = format!("{watcher:?}");
    assert!(rendered.contains("joinable_threads: 1"), "got: {rendered}");
}
```

`/proc/version` は procfs 上にあり nodev なのでマーク対象外。`cat` のバイナリ本体（`/bin/cat`、ルート上）の open が観測される。

- [ ] **Step 2: 非特権環境では ignored と報告されることを確認する**

```bash
cargo test -p orchestrator --test fanotify_integration 2>&1 | tail -10
```

期待: 2 件とも `ignored`（`0 passed; 0 failed; 2 ignored` の表示）。PASS と報告されないことが重要で、
CI の緑が「fanotify を検証した」という誤った印象を与えないようにする。

- [ ] **Step 3: 特権環境で実際に走らせる**

```bash
cargo build --tests
sudo -E env "PATH=$PATH" cargo test -p orchestrator --test fanotify_integration \
     -- --ignored --nocapture 2>&1 | tail -30
```

期待: 2 件 PASS。ログに `fanotify filesystem marks updated targets=N added=N failed=0` が出る。
`sudo` を付け忘れた場合は `this test requires CAP_SYS_ADMIN` で明確に失敗する。

- [ ] **Step 4: スパイク項目を実機で確認する**

`RUST_LOG=debug` で本体を短時間動かし、スペックの未検証項目を潰す。

```bash
sudo -E RUST_LOG=orchestrator=debug cargo run -p cli -- --no-persist --no-prefetch 2>&1 | head -60
```

確認する内容:

1. **`O_PATH` の可否** — `fanotify_mark rejected an O_PATH descriptor` が出なければ `O_PATH` が使えている。出た場合はフォールバックが働いており、その旨をスペックの該当箇所に追記する。
2. **マーク対象** — `fanotify filesystem mark added` の一覧が `findmnt -o SOURCE,TARGET,FSTYPE` の実ディスク行と一致するか。特に snap の squashfs と外付けドライブが含まれること。
3. **ホットプラグ** — 起動したまま USB ドライブを挿し、`fanotify filesystem marks updated added=1` が数秒以内に出ること。抜いたあと挿し直しても再びマークされること（`retain_present` の検証）。
4. **`POLLPRI` の挙動** — マウント変化がないときに `fanotify filesystem marks updated` が繰り返し出ていないこと。出ているならレートリミットが効いておらず `MIN_ENUMERATE_INTERVAL` の見直しが要る。
5. **zfs** — zfs のある環境があれば `grep zfs /proc/filesystems` で nodev かどうかを確認し、nodev でなければ `mountinfo.rs` の `ALWAYS_MARK_FS` から `"zfs"` を削る。

- [ ] **Step 5: コミット**

```bash
git add crates/orchestrator/tests/fanotify_integration.rs
git commit -m "test(fanotify): add privileged integration tests"
```

---

## 実装後の確認

```bash
rustfmt --edition 2024 --check crates/orchestrator/src/observation/fanotify/*.rs
cargo clippy -p orchestrator --all-targets 2>&1 | grep -F 'observation/fanotify'
cargo test --doc --all-features --workspace
cargo test --workspace
```

整形と clippy は本作業で触ったファイルに限定して確認する。ワークスペース全体の
`cargo fmt --check --all` と `cargo clippy --all-targets --all-features` は pristine の master でも
失敗するため、合否の指標として使えない（ツールチェーンのバージョンドリフト）。この既存の不整合は
別 issue として切り出すこと。
`fanotify_integration.rs` の 2 件は `#[ignore]` なので CI では走らない。特権環境で
`sudo -E cargo test -p orchestrator --test fanotify_integration --run-ignored all` を
別途通しておくこと。

`docs/superpowers/` 配下のスペックと計画書は untracked のまま残す。コミットに含めないこと。
