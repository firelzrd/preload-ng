#![forbid(unsafe_code)]

//! 見えなかったプロセスを数えて表に出すこと。
//!
//! 非 root で走らせると、他ユーザのプロセスは `/proc/[pid]/exe` も
//! `/proc/[pid]/maps` も読めない（`PTRACE_MODE_READ_FSCREDS`）。そのプログラムは
//! 二度とモデルに入らないのに、以前は `debug!` を出して飛ばすだけで、統計にも
//! 警告にも一切現れなかった。「このアプリが温まらない」理由に辿り着く手段が
//! なかった。
//!
//! これは実際の `/proc` を読む。環境で数が変わるので、テスト側で同じ基準の
//! 独立した数え上げをして突き合わせる。

use orchestrator::observation::{ObservationSource, ProcfsSource};

/// `PF_KTHREAD`。`/proc/[pid]/stat` のフラグ欄。
const PF_KTHREAD: u32 = 0x0020_0000;

/// テスト側で独立に数える。実装と同じ判定を、実装のコードを通さずに行う。
///
/// 返すのは (ユーザ空間プロセス数, exe を読めなかった数)。
fn count_from_proc() -> (u64, u64) {
    let mut userspace = 0u64;
    let mut unreadable = 0u64;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // comm は括弧で囲まれ空白を含みうるので、最後の ')' から先を読む。
        let Some(rest) = stat.rsplit_once(") ").map(|(_, rest)| rest) else {
            continue;
        };
        let Some(flags) = rest
            .split_whitespace()
            .nth(6)
            .and_then(|f| f.parse::<u32>().ok())
        else {
            continue;
        };
        if flags & PF_KTHREAD != 0 {
            continue;
        }
        userspace += 1;
        if std::fs::read_link(format!("/proc/{pid}/exe")).is_err() {
            unreadable += 1;
        }
    }
    (userspace, unreadable)
}

/// 報告された値が、走査を挟んだ 2 回の独立した数え上げの区間に入ること。
///
/// 固定の許容幅で 1 回の数え上げと比べると、テストが並列に走ってプロセスが
/// 増減しただけで落ちる。走査の**前後**で数えれば、走査時点の真の値はその区間に
/// 挟まれる。区間に入っているかを見るのが、churn に対して素直な判定。
fn assert_bracketed(label: &str, reported: u64, before: u64, after: u64) {
    // 走査中に生まれて死んだプロセスの分だけ、区間の外に出ることがある。
    const SLACK: u64 = 8;
    let low = before.min(after).saturating_sub(SLACK);
    let high = before.max(after) + SLACK;
    assert!(
        (low..=high).contains(&reported),
        "{label}: 報告 {reported} が区間 [{low}, {high}] の外（走査前 {before} / 走査後 {after}）"
    );
}

#[test]
fn the_scan_reports_how_many_processes_it_could_not_read() {
    let before = count_from_proc();
    let mut source = ProcfsSource::new();
    source.collect(0, 1).expect("scan /proc");
    let after = count_from_proc();

    let stats = source.stats().expect("procfs reports stats");
    let reported_userspace = *stats.detail.get("userspace_pids").expect("userspace_pids");
    let reported_unreadable = *stats
        .detail
        .get("unreadable_pids")
        .expect("unreadable_pids");

    assert!(
        reported_userspace > 0,
        "ユーザ空間プロセスが 1 つも数えられていない"
    );
    assert_bracketed(
        "ユーザ空間プロセス数",
        reported_userspace,
        before.0,
        after.0,
    );
    assert_bracketed(
        "読めなかったプロセス数",
        reported_unreadable,
        before.1,
        after.1,
    );
}

/// カーネルスレッドを「読めなかった」に混ぜないこと。
///
/// 混ぜると本当の穴が埋もれる。開発機では 473 プロセス中 251 がカーネルスレッド
/// で、ユーザ空間の読めないプロセスは 70 しかなかった。混ぜれば 321 になり、
/// 「非 root だから 70 見えていない」という肝心の情報が消える。
///
/// errno では区別できない。非 root では `/proc/[pid]/exe` の readlink が
/// カーネルスレッドでも権限拒否でも同じ `EACCES` を返す。
#[test]
fn kernel_threads_are_excluded_from_the_counts() {
    let mut source = ProcfsSource::new();
    source.collect(0, 1).expect("scan /proc");
    let stats = source.stats().expect("stats");

    let userspace = *stats.detail.get("userspace_pids").unwrap();
    let unreadable = *stats.detail.get("unreadable_pids").unwrap();

    assert!(
        unreadable <= userspace,
        "読めなかった数 {unreadable} がユーザ空間プロセス数 {userspace} を超えている"
    );

    // 数えた「ユーザ空間プロセス」が、全プロセスからカーネルスレッドを引いた数と
    // 一致すること。これが成り立てば、カーネルスレッドはどちらの数にも入っていない。
    // カーネルスレッドを数えていれば、この機械では 2 倍以上ずれる。
    let (all, kthreads) = count_all_and_kthreads();
    let expected = all.saturating_sub(kthreads);
    assert_bracketed("ユーザ空間プロセス数", userspace, expected, expected);
    assert!(
        kthreads > 0,
        "カーネルスレッドが 1 つも見つからないのは不自然"
    );
}

fn count_all_and_kthreads() -> (u64, u64) {
    let mut all = 0u64;
    let mut kthreads = 0u64;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(rest) = stat.rsplit_once(") ").map(|(_, rest)| rest) else {
            continue;
        };
        let Some(flags) = rest
            .split_whitespace()
            .nth(6)
            .and_then(|f| f.parse::<u32>().ok())
        else {
            continue;
        };
        all += 1;
        if flags & PF_KTHREAD != 0 {
            kthreads += 1;
        }
    }
    (all, kthreads)
}
