# fanotify マウント監視の再構成

Date: 2026-08-18
Status: Draft（未コミット）
Related: PR firelzrd/preload-ng#1 "Monitor mounted filesystems with fanotify"

> **訂正 (2026-08-19)**: 本文書の前提 I4「`fanotify_mark` は O_PATH の dirfd を
> そのまま受理する（`fanotify_user.c` に `FMODE_PATH` を弾く検査は存在しない）」は
> **誤り**である。検査は fanotify 側ではなく `fdget()` の内部にある:
> `fanotify_find_path` は dirfd を `fdget()` で解決し
> (`fs/notify/fanotify/fanotify_user.c:1017`)、`fdget()` は
> `__fget_light(fd, FMODE_PATH)` (`fs/file.c:1135`) として
> `f_mode & FMODE_PATH` のファイルを弾く (`fs/file.c:1123`)。したがって O_PATH で
> 開いた fd を渡すと `fanotify_mark` は必ず `EBADF` を返す。Linux 6.12 の実機で
> `fanotify_mark(9, FAN_MARK_ADD|FAN_MARK_FILESYSTEM, FAN_OPEN, 11, NULL) = -1 EBADF`
> を確認した。現在の実装は O_RDONLY で開き、FUSE のブロック対策は open を
> 使い捨てスレッドに逃がして時間制限を掛ける方式に変更してある。
> 詳細は `2026-08-19-observability-tui-bench-design.md` を参照。

## 背景

`FanotifyWatcher` は `/` に対してのみ `FAN_MARK_FILESYSTEM` を張る（`crates/orchestrator/src/observation/fanotify_watcher.rs:56-72`）。`FAN_MARK_FILESYSTEM` は superblock 単位のマークなので、別デバイス上のマウント（外付け SSD 上の Steam ライブラリ、`/media` の NTFS ドライブ、snap の squashfs など）からはイベントが一切届かない。PR #1 はこれを問題視した提案で、動機は妥当である。

検証環境（本設計を書いたマシン）の実測でも、外付け NTFS が `8:2 /media/user/ボリューム` にマウントされている一方でルートは `259:2 ext4` であり、現行実装ではこのドライブは観測対象外であることが確認できた。

PR #1 の実装には別途レビューで 15 点の指摘を出した。本設計はその指摘を個別に修正するのではなく、構造で解消することを狙う。

## 検証済みの事実

実装判断の根拠。すべて本リポジトリまたは実機で確認済み。

1. fanotify 由来の `MapSeen` も `crates/orchestrator/src/observation/model_updater.rs:79` で `policy.allow_map()` を通る。よって `fanotify_watcher.rs` の `SKIP_PREFIXES` は権威ではなく性能目的の前段フィルタにすぎない。
2. `docs/ADR.md:49-53` は AdmissionPolicy を "the only place that enforces filters (min size, exeprefix, mapprefix)" と規定している。現行の `SKIP_PREFIXES` と PR #1 の `should_skip_observed_path` はどちらもこの決定に反する。
3. `docs/ADR.md:44` は Observation の契約として "Paths are sanitized (no deleted/prelink noise)" を定める。`procfs_scanner.rs:70` は `(deleted)` を除去しているが、fanotify のリーダーループはしていない。既存の契約違反。
4. `procfs-core 0.18.0` の `MountInfo::from_line` は mountinfo のフィールドを `PathBuf::from` するだけで 8 進エスケープを解除しない（`src/process/mount.rs:130-137`）。したがってエスケープ解除は呼び出し側の責任であり、二重デコードの懸念はない。同関数は `pub` なので、フィクスチャ行からテスト用の `MountInfo` を組み立てられる。
5. `/proc/filesystems` は疑似・ネットワーク fs を `nodev` として分類する。実機確認では `fuse`・`overlay`・`cifs`・`smb3`・`tmpfs`・`ecryptfs` が nodev、`fuseblk`・`squashfs`・`btrfs`・`ntfs3`・`vfat`・`ext4` が dev 付き。PR #1 が 38 行の denylist と `fuse`/`fuseblk` の特別扱いで手書きしていた分類は、カーネルが既に持っている。
6. btrfs はサブボリュームごとに匿名ブロックデバイス（`0:xx`）を持つ。よって「majmin のメジャー番号が 0 以外」だけを判定条件にすると btrfs ルートが除外される。
7. `nix 0.31.1` の `Fanotify` は `OwnedFd` 1 本のみの構造体で `Send + Sync` を自動導出し、`mark(&self, ..)` と `read_events(&self)` はどちらも `&self` を取る（`src/sys/fanotify.rs:297-330, 357`）。`Arc<Fanotify>` を複数スレッドで共有する構成が追加のロックなしに成立する。
8. `nix` は `InitFlags::FAN_UNLIMITED_QUEUE` と `OFlag::O_PATH` を公開している。現行の `Fanotify::init` は `FAN_UNLIMITED_QUEUE` を指定しておらず、キュー長は既定の 16384 に制限されている（`fanotify_watcher.rs:46`）。
9. キュー溢れは `fanotify_watcher.rs:135-137` で無言に破棄されており、ログもカウンタもない。

## 目的

- 別デバイス上のマウントを監視対象に含める（PR #1 の本来の目的）。
- 起動後にマウントされたデバイスにも追従する（PR #1 が制約として認めていた点）。
- 応答しないマウントがデーモンの起動やイベント処理を止めないようにする。
- fanotify サブシステムを ADR の設計（フィルタは AdmissionPolicy のみ）に戻す。
- マウント選別ロジックを純関数として単体テスト可能にする。

## 非スコープ

- fanotify 対象 fs を設定ファイルで上書きする仕組み。選別ロジックを 1 つの純関数に閉じ込めるので後から追加は容易であり、現時点では YAGNI として見送る。
- マウント抽象の汎用化（`observation/mounts.rs` として procfs_scanner 等からも使える形にする案）。現時点で消費者は fanotify だけ。
- prefetch 側のデバイス単位 I/O 制御。

## 設計

### 選別ポリシー

38 エントリの denylist を 2 つのルールに置き換える。

```
マークする ⟺  fs_type のベース型が /proc/filesystems で nodev でない
           ∨  majmin のメジャー番号が 0 でない
```

第 1 項が btrfs と zfs を救い（事実 6）、第 2 項が `fuse.ntfs-3g` のようなベース型 `fuse`（nodev）だが実デバイス裏付けのあるマウントを救う。`fuse.sshfs` はベース型 nodev かつ `0:xx` なので両項とも外れて除外される。ベース型は `fuse.ntfs-3g` → `fuse` のように最初の `.` までを取る。

これに 1 つの無条件ルールを加える。

```
/ を支える superblock は、上記の判定結果によらず必ずマークする
```

overlay ルート（コンテナ、Live ISO）で fanotify が丸ごと無効化されるのを防ぐ。PR #1 は overlay を除外リストに入れた結果、そうした環境で候補ゼロとなり `try_new()` が `None` を返す回帰を生んでいた。

検証環境の 24 マウント全件でこのポリシーは期待どおりに動く。ext4 `/`、vfat `/boot/efi`、ntfs3 `/media/user/ボリューム`、squashfs `/snap/*` 6 本をマークし、cifs 2 本・fuse.portal 2 本・fuse.gvfsd-fuse 2 本・各種疑似 fs を除外する。

zfs が `/proc/filesystems` で nodev 扱いかは検証環境に zfs がなく未確認。nodev だった場合は匿名デバイスと組み合わさって 2 つのルールの両方から漏れる。そのため `ALWAYS_MARK_FS = ["zfs"]` という明示の例外を 1 つだけ置く。実機で zfs が nodev でないことが確認できれば、この定数は無害な no-op になる。

### パスフィルタの全廃

nodev fs をマークしなくなる結果、`/proc/`・`/sys/`・`/dev/`・`/run/`・`/tmp/` からはそもそもイベントが発生しない（すべて proc/sysfs/devtmpfs/tmpfs = nodev）。`SKIP_PREFIXES` と PR #1 の `should_skip_observed_path` は不要になるため両方削除する。

これにより事実 2 の ADR 違反が解消される。`FanotifyWatcher` に設定を渡す必要もなくなり、`try_new()` のシグネチャは現状維持でよい。

`mapprefix` への `/run/media/`・`/run/mnt/` 追加（PR #1 の `crates/config/src/system.rs` と `docs/config.example.toml` の変更）は採用する。`accept_path` は最長プレフィックス一致なので（`admission.rs:89-109`）、`"!/run/"`（6 文字）に対して `"/run/media/"`（11 文字）が勝ち、意図どおり許可側に倒れる。これは Arch/Fedora 系の udisks2 が `/run/media/$USER/` を使うために必要な変更である。Debian/Ubuntu 系の `/media/$USER/` は既定の `"/"` に拾われるため元から通っている。

### モジュール構成

```
crates/orchestrator/src/observation/fanotify/
├── mod.rs        FanotifyWatcher — スレッド 2 本の生成・停止・drain
├── mountinfo.rs  選別の純関数群。fanotify に一切依存しない
├── marks.rs      MountMarker — 専用スレッド。mountinfo を POLLPRI で監視し差分マーク
└── reader.rs     イベントループ
```

現行の `observation/fanotify_watcher.rs`（約 250 行）を置き換える。公開 API（`FanotifyWatcher::try_new`、`drain`、`Debug` 実装）は変更しないので、`main.rs` と `procfs_scanner.rs` は無改修。

#### mountinfo.rs

fanotify にも `Fanotify` 型にも依存しない純関数だけを置く。自前の mountinfo パーサは持たず、`procfs-core` の `MountInfo::from_line` を使う（事実 4）。

- `decode_mount_path(&Path) -> PathBuf` — mountinfo の 8 進エスケープ（`\040` 空白、`\011` タブ、`\012` 改行、`\134` バックスラッシュ）を解除する。`0o400` 以上は非エスケープとして扱う。`OsString::from_vec` で組み立て、`String::from_utf8_lossy` は使わない（非 UTF-8 パスを壊さないため）。
- `NodevSet` — `/proc/filesystems` の内容から nodev 集合を構築する。入力は `&str` で受け、ファイル読み取りは呼び出し側の責任にする（テスト注入のため）。
- `select_mark_targets(&[MountInfo], &NodevSet) -> Vec<MarkTarget>` — 選別ポリシーを適用し、マーク候補を返す。`MarkTarget { mount_point: PathBuf, expected_dev: u64, fs_type: String }`。`expected_dev` は `majmin` を makedev したもの。`/` の無条件ルールもこの関数が担う（`mount_point == "/"` の行は判定結果によらず必ず含める）ため、ポリシー全体が純関数としてテストできる。

#### marks.rs

`MountMarker` は `Arc<Fanotify>` と停止フラグを持ち、専用スレッドで動く。

```
notify_fd = open("/proc/self/mountinfo", O_RDONLY|O_CLOEXEC)   // 通知専用
marked: FxHashSet<u64>                                          // マーク済み superblock の st_dev
attempted: FxHashSet<u64>                                       // 失敗して再試行しない sb
loop {
    enumerate_and_mark();                    // 冪等
    poll([notify_fd: POLLPRI|POLLERR], 500ms);
    if stop.load() { break }
    // 前回の enumerate から最短 1s のレートリミット
}
```

`notify_fd` は通知チャネルとしてのみ使い、内容の読み取りは `procfs::process::Process::myself().mountinfo()` に任せる。**`poll` の `revents` を必ず検査し、`POLLPRI` か `POLLERR` が立ったときだけ列挙する。** これを怠ると経過時間だけで列挙する実質的なポーリングタイマになり、マウント変化のない定常状態でも毎秒 9〜11 システムコールと mountinfo 全行のパースが永久に続く（このデーモンのモデル更新周期は 20 秒なので 20〜40 倍の頻度になる）。正しく実装すれば定常状態は poll 2 回/秒のみでパースはゼロになる。

既に列挙待ちの状態では `poll` せず残り時間だけ眠る。`POLLPRI` のラッチは読むまで消えないので取りこぼしはない。`poll` のエラーは握り潰さず、初回を `warn!` で出してバックオフする（握り潰すと 100% CPU で回りうる）。poll タイムアウト 500ms は既存リーダースレッドの停止パターンに合わせ、シャットダウン遅延を有界にする。

レートリミットの判定は `should_enumerate(last: Option<Instant>, now: Instant) -> bool` として純関数に切り出し、マウント権限なしで単体テストできるようにする。

各候補の処理:

```
// expected_dev は majmin を makedev したもの。open 前に得られる
if marked.contains(expected_dev) || attempted.contains(expected_dev) { continue }
fd = open(mount_point, O_PATH|O_CLOEXEC|O_DIRECTORY)   // 失敗 → attempted.insert(expected_dev)
st = fstat(fd)                                         // O_PATH でも fstat は可
if st.st_dev != expected_dev { continue }              // over-mount → 記録せず飛ばす
fan.mark(FAN_MARK_ADD|FAN_MARK_FILESYSTEM, FAN_OPEN, fd, None)
marked.insert(expected_dev)
```

判定を open の前に置くのは、マウント変化のたびに全マウントを開き直さないため。`marked` と `attempted` のキーは `majmin` から求めた `expected_dev` で統一する。open 失敗時には `st_dev` が得られないので、キーを `st_dev` にすると `attempted` に記録できなくなる。

`st_dev != expected_dev` の行を記録せずに飛ばすのは、その地点が別マウントに覆われていて意図した superblock を開けていないため。覆っている側は自分の mountinfo 行で処理される。PR #1 は `majmin` 文字列で dedup していたため、覆われた地点を開いて別 superblock にマークしたうえで本来の fs を済み扱いにしてしまう。

`attempted` は列挙のたびに、現在 mountinfo に存在する `expected_dev` だけを残すよう間引く。取り外して挿し直したデバイスが恒久的に除外されたままになるのを防ぐ。

btrfs はサブボリュームごとに異なる匿名デバイスを持つ一方 superblock は 1 つなので、サブボリューム数だけ `fanotify_mark` が呼ばれる。`FAN_MARK_ADD` は同一 superblock に対して冪等なので害はないが、ログに出す件数は「マークしたマウント」であって「superblock 数」ではない。フィールド名は `targets` とする。

#### reader.rs

現行のイベントループを移設し、4 点を変更する。

1. `SKIP_PREFIXES` の削除。
2. `(deleted)` サフィックスを持つパスの除去（事実 3 の ADR 契約への復帰）。`procfs_scanner.rs:70` と同じ判定を使う。
3. パスベース `std::fs::metadata(&file_path)` から fd ベース `fstat(event.fd())` への変更。パス再解決が消えて TOCTOU がなくなり、`FileMeta` の `size`/`device`/`inode` は `st_size`/`st_dev`/`st_ino` から直接取れる。FUSE 上のファイルで属性取得がサーバに往復する可能性は残るので緩和策であって根治ではない。
4. オーバーフロー計上。`event.fd()` が `None` を返した回数を `AtomicU64` で数え、`drain()` のタイミングで増分があれば `warn!` する。

#### mod.rs

```
FanotifyWatcher::try_new()
 ├ Fanotify::init(FAN_CLOEXEC|FAN_CLASS_NOTIF|FAN_NONBLOCK|FAN_UNLIMITED_QUEUE)
 │    失敗 → warn!(?err) → None
 ├ / を同期マーク（無条件ルール）
 │    失敗 → warn!(?err) → None
 ├ spawn "fanotify-reader"  ← Arc<Fanotify>
 └ spawn "fanotify-marks"   ← Arc<Fanotify>
```

`/` だけを同期マークするのは意図的な設計。ルートは常に応答するのでハングの現実的リスクがなく、「マークできなければ fanotify は使えない」という現行の失敗判定をそのまま保てる。それ以外のマウントはすべてマーカースレッド送りにするので、応答しない `fuseblk` などで起動がブロックすることは構造的に起こりえなくなる。PR #1 が導入した `marked == 0 → None` という判定自体が不要になる。

`FAN_UNLIMITED_QUEUE` の追加は、監視対象が増えることによるキュー溢れへの一次対策。`CAP_SYS_ADMIN` を要するが fanotify 自体が既に要求している。

`Drop` では停止フラグを立てて両スレッドを join する。現行の停止処理を踏襲する。

### エラー処理

| 事象 | 扱い |
|---|---|
| `fanotify_init` 失敗 | `warn!(?err)` → `None`（現状維持） |
| `/` のマーク失敗 | `warn!(?err)` → `None`（PR #1 で失われた `?err` を復活） |
| 個別マウントのマーク失敗（EPERM / ENOSPC） | `warn!(?err, path, fs_type)` |
| 個別マウントのマーク失敗（その他） | `debug!` + `attempted` に記録して再試行しない |
| 個別マウントの open 失敗 | `debug!` + `attempted` に記録 |
| mountinfo 読み取り失敗 | `warn!(?err)` → 次の poll まで待機。`/` はマーク済みなので致命的でない |
| マーカースレッド spawn 失敗 | `warn!` → リーダーのみで継続 |
| キュー溢れ | `drain()` 時に増分があれば `warn!(dropped)` |

EPERM と ENOSPC（`/proc/sys/fs/fanotify/max_user_marks` 枯渇）を `warn!` に上げるのは、これが「外付けドライブが prefetch されない」という利用者の第一報に対する唯一の手がかりになるため。PR #1 では個別失敗がすべて `trace!` に落ちており、既定では何も出力されなかった。

初回列挙の完了時に `info!(marked, skipped, failed)` を 1 行出す。2 回目以降は差分がある場合のみ出す。

## テスト戦略

### 純関数テスト（`mountinfo.rs`、CI で常時実行）

`select_mark_targets` はテーブル駆動。フィクスチャには検証環境で実測した 24 行の mountinfo をそのまま使い、加えて手で組んだケースを足す。

- btrfs サブボリューム複数行（同一 superblock・異なる `majmin`）が重複マークにならないこと
- overlay ルートのみの構成で `/` の無条件ルールが効くこと
- bind mount の重複が 1 回に畳まれること
- `fuse.ntfs-3g`（ベース型 nodev・実デバイス）が通ること
- `fuse.sshfs`・`cifs`・`overlay`・`tmpfs` が落ちること
- `squashfs`（snap）が通ること
- btrfs サブボリューム複数行がそれぞれ候補に上がること（同一 superblock への重複マークは冪等なので許容する）

`decode_mount_path`:

- `"/run/media/andy/My\040Games"` → `/run/media/andy/My Games`
- `"/mnt/Steam\134Library"` → `/mnt/Steam\Library`
- 末尾の不完全エスケープ `"/mnt/a\04"` が壊れないこと
- 非 8 進継続 `"\x41"`、8/9 を含む `"\089"` が非エスケープとして扱われること
- `"\777"` が切り捨てられず非エスケープとして扱われること
- デコード結果の冪等性
- 非 UTF-8 バイト列を含むパスが壊れないこと

`NodevSet`: 実測した `/proc/filesystems` の内容を文字列フィクスチャとして 1 ケースにする。空入力、`nodev` 行のみ、末尾改行なしも足す。

### 統合テスト（`crates/orchestrator/tests/fanotify_integration.rs`）

`/proc/self/status` の `CapEff` を読み、`CAP_SYS_ADMIN` がなければ早期 return する。既存の `procfs_integration.rs` は `#[cfg(target_os = "linux")]` だけで権限チェックの前例がないため、ヘルパを 1 つ足す。GitHub Actions の ubuntu-latest は非 root なので CI では常に skip され、実質的なカバレッジは純関数テスト側で確保する。

確認する内容: `try_new()` が `Some` を返すこと、初回列挙後に `/` 以外の superblock が `marked` に入ること、`drain()` が観測イベントを返すこと。

over-mount の検出（`st_dev != expected_dev` の行を記録しないこと）は `fstat` の実行時結果に依存するため純関数テストでは書けない。`tmpfs` を既存マウントポイントに重ねて確認する統合テストとして書くか、`fstat` を注入可能にするかは実装時に判断する。

## 実装前に確認するスパイク項目

検証環境は `CapEff=0` のため fanotify の実挙動を確認できなかった。実装前に `CAP_SYS_ADMIN` のある環境で以下を確認する。

1. ~~`fanotify_mark` が `O_PATH` の dirfd を受理するか。~~ **解決済み（2026-08-19、カーネルソース読解）。** 受理する。`fanotify_find_path` は `filename == NULL` のとき `fdget(dfd)` して `f_path` を取るだけで、`FMODE_PATH` を弾く検査がファイル全体に存在しない（`fs/notify/fanotify/fanotify_user.c:1007-1035`、Linux 6.12.74）。フォールバック機構は不要なので削除した。

   ただし `O_PATH` だけではブロック回避にならないことが判明した。over-mount 検証のための `fstat` が `vfs_getattr` → `i_op->getattr` を通るため、FUSE では属性キャッシュが切れているとサーバ応答を無期限に待つ。`fuseblk` は nodev なしで登録され必ずマーク対象になるので、これは想定ユースケース（ntfs-3g / exfat-fuse の外付けドライブ）そのものに当たる。対策として、ベース型が `fuse` / `fuseblk` のターゲットでは over-mount 検証を行わず `majmin` 由来の値をそのまま使う。加えてマーカースレッドは `Drop` で join しない。
2. zfs が `/proc/filesystems` で nodev 扱いか。nodev なら匿名デバイスと組み合わさって除外されるので、選別ポリシーに明示的な例外が要る。
3. overlay superblock への `FAN_MARK_FILESYSTEM` が実際にイベントを配送するか。配送しないなら `/` の無条件ルールは overlay ルート環境で無意味になるが、`None` を返すよりは害がない。
4. ~~`/proc/self/mountinfo` の `POLLPRI` が新規オープン直後に立つか。~~ **解決済み（2026-08-19、カーネルソース読解）。** 立たない。`mounts_open_common` が open 時に `m->poll_event = ns->event` を代入する（`fs/proc_namespace.c:276`）。また `mounts_poll` は報告と同時に `m->poll_event = event` を更新するため立ち続けもしない（同 `:30-35`）。1 回のマウント事象につき 1 回だけ即時 return する自己クリアのラッチである。

   したがって「新規オープン直後の POLLPRI を避けるためにレートリミットが要る」という当初の根拠は誤りだった。レートリミットは残すが、目的は連続したマウント事象で列挙が過剰に走るのを抑えることに変わる。また `mounts_poll` は常に `EPOLLIN | EPOLLRDNORM` も返すため、**POLLIN を要求してはいけない**（毎回即時 return する）。

## PR #1 の扱い

`crates/config/src/system.rs` の `mapprefix` 追加、`docs/config.example.toml`、`crates/orchestrator/src/observation/admission.rs` のテストはそのまま採用する。ADR 的に正しい層での変更はこの 3 つ。`README.md` の記述は選別ポリシーの説明を書き換えたうえで流用する。

`fanotify_watcher.rs` の 230 行は本設計では別物になる。作者には、マウント監視という指摘は正しく config 変更は取り込むこと、実装はカーネルの nodev 分類を使う形に置き換えること、起動後のマウント追従も入れることを伝える。

## 影響範囲

- 変更: `crates/orchestrator/src/observation/fanotify_watcher.rs` を削除し `observation/fanotify/` 4 ファイルに置き換え
- 変更: `crates/orchestrator/src/observation/mod.rs`（モジュール宣言のみ）
- 変更: `crates/config/src/system.rs`、`docs/config.example.toml`、`README.md`
- 追加: `crates/orchestrator/tests/fanotify_integration.rs`
- 無改修: `crates/cli/src/main.rs`、`crates/orchestrator/src/observation/procfs_scanner.rs`（公開 API 不変）
