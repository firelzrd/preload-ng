#![forbid(unsafe_code)]

//! Count the processes that could not be seen and surface them.
//!
//! Run as non-root, neither `/proc/[pid]/exe` nor `/proc/[pid]/maps` of other users'
//! processes can be read (`PTRACE_MODE_READ_FSCREDS`). Those programs never get into the
//! model, yet previously they were just skipped with a `debug!`, showing up in neither the
//! statistics nor any warning. There was no way to get to the reason "this app never gets
//! warmed".
//!
//! This reads the real `/proc`. The numbers vary by environment, so the test makes its own
//! independent count by the same criteria and compares.

use orchestrator::observation::{ObservationSource, ProcfsSource};

/// `PF_KTHREAD`. The flags field of `/proc/[pid]/stat`.
const PF_KTHREAD: u32 = 0x0020_0000;

/// Counted independently by the test. The same judgement as the implementation, without going
/// through its code.
///
/// Returns (number of user-space processes, number whose exe could not be read).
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
        // comm is in parentheses and may contain spaces, so read from the last ')' on.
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

/// The reported value falls within the interval of 2 independent counts taken around the scan.
///
/// Comparing against a single count with a fixed tolerance fails just because tests run in parallel
/// and processes come and go. Counting **before and after** the scan brackets the true value at
/// scan time. Checking it is inside the interval is the straightforward test under churn.
fn assert_bracketed(label: &str, reported: u64, before: u64, after: u64) {
    // Processes born and dead during the scan can push it outside the interval by that many.
    const SLACK: u64 = 8;
    let low = before.min(after).saturating_sub(SLACK);
    let high = before.max(after) + SLACK;
    assert!(
        (low..=high).contains(&reported),
        "{label}: reported {reported} is outside the interval [{low}, {high}] \
         (before scan {before} / after scan {after})"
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
        "not a single user-space process was counted"
    );
    assert_bracketed(
        "user-space processes",
        reported_userspace,
        before.0,
        after.0,
    );
    assert_bracketed(
        "unreadable processes",
        reported_unreadable,
        before.1,
        after.1,
    );
}

/// Kernel threads are not mixed into "could not be read".
///
/// Mixing them in would bury the real holes. On the development machine, 251 of 473 processes
/// were kernel threads, and only 70 were unreadable user-space processes. Mixed in, it would be
/// 321, and the key fact "70 are invisible because it is not root" would be lost.
///
/// errno cannot tell them apart. For non-root, readlink of `/proc/[pid]/exe` returns the same
/// `EACCES` for a kernel thread and for a permission denial.
#[test]
fn kernel_threads_are_excluded_from_the_counts() {
    let mut source = ProcfsSource::new();
    source.collect(0, 1).expect("scan /proc");
    let stats = source.stats().expect("stats");

    let userspace = *stats.detail.get("userspace_pids").unwrap();
    let unreadable = *stats.detail.get("unreadable_pids").unwrap();

    assert!(
        unreadable <= userspace,
        "the unreadable count {unreadable} exceeds the user-space process count {userspace}"
    );

    // The counted "user-space processes" equal all processes minus kernel threads.
    // If this holds, kernel threads are in neither count.
    // If kernel threads were counted, this machine would be off by more than a factor of 2.
    let (all, kthreads) = count_all_and_kthreads();
    let expected = all.saturating_sub(kthreads);
    assert_bracketed("user-space processes", userspace, expected, expected);
    assert!(
        kthreads > 0,
        "finding not a single kernel thread is implausible"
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
