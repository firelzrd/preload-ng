#![forbid(unsafe_code)]

//! 外部プロセスを観測の情報源として扱う。
//!
//! デーモンがプラグインを子プロセスとして起動し、stdout から NDJSON を読み続ける。
//! `collect()` は溜まった分を引き取るだけで、`FanotifySource` と同じ形になる。
//!
//! # 落ちても止まらない
//!
//! プラグインは第三者のコードで、落ちることを前提にする。子が死んだら
//! 指数バックオフで起動し直し、その間 `collect()` は空を返す。デーモンは
//! 他の情報源で走り続ける。監視が 1 つ止まることと prefetch が止まることは
//! 別の事故で、前者を後者に昇格させない。

use super::protocol::{Hello, PROTOCOL_VERSION, PluginMessage, PluginOrigin, to_event};
use crate::error::Error;
use crate::observation::{
    ObservationOrigin, ObservationSource, ScanWarning, SourceOutput, SourceStats,
};
use crate::plugin_io::{BoundedLines, Line};
use std::io::{BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// 再起動のバックオフ。連続で落ちるプラグインで CPU を焼かないための下限と、
/// 復旧を諦めないための上限。
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// 1 回の `collect` で引き取るイベント数の上限。
///
/// 暴走したプラグインが 1 tick でメモリを食い潰すのを防ぐ。超えた分は
/// 取りこぼしとして数える。
const MAX_BUFFERED: usize = 100_000;

/// 1 行の長さの上限（stdout と stderr）。
///
/// 1 メッセージに載るパスは高々 2 本で、`PATH_MAX` は 4096。改行を送らずに
/// 書き続けるプラグインでメモリが伸びないための上限で、超えた行は捨てて
/// 取りこぼしとして数える。
const MAX_LINE: usize = 64 * 1024;

/// 1 回の `collect` で引き取る警告の上限。
///
/// 警告はイベントと別のバッファに溜まるので、[`MAX_BUFFERED`] は効かない。
/// 超えた分は `warnings_dropped` として数える。
const MAX_WARNINGS: usize = 64;

#[derive(Debug, Clone)]
pub struct PluginConfig {
    /// 起動するコマンド。
    pub command: std::path::PathBuf,
    pub args: Vec<String>,
    /// exec 前に降格するユーザ（uid, gid）。`None` ならデーモンと同じ特権。
    ///
    /// デーモンは root + `CAP_SYS_ADMIN` で動くので、第三者のコードを同じ特権で
    /// 走らせないことがプロセス外にする主な理由のひとつ。
    pub drop_to: Option<(u32, u32)>,
}

#[derive(Debug, Default)]
struct Counters {
    events_emitted: AtomicU64,
    events_dropped: AtomicU64,
    restarts: AtomicU64,
    /// 受け取った警告の累計（捨てたものも含む）。
    warnings: AtomicU64,
    /// [`MAX_WARNINGS`] を超えて捨てた警告。
    warnings_dropped: AtomicU64,
    /// `ready` より前に届いて捨てたイベント。`events_dropped` にも含まれる。
    events_before_ready: AtomicU64,
    /// プラグインが名乗った出所。`Ready` を受け取るまでは未確定。
    origin_is_file_open: AtomicBool,
    ready: AtomicBool,
}

#[derive(Default)]
struct Buffer {
    messages: Vec<PluginMessage>,
    warnings: Vec<String>,
}

pub struct PluginSource {
    name: String,
    config: PluginConfig,
    buffer: Arc<Mutex<Buffer>>,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    /// 走っている子プロセス。停止時に殺すために共有する。
    ///
    /// 停止フラグだけでは足りない。リーダースレッドは子の stdout を読んで
    /// ブロックしており、子が終わるまで戻ってこない。子を殺して stdout を
    /// 閉じさせるのが、確実にリーダーを起こす唯一の方法。これが無いと
    /// デーモンの終了がプラグインの寿命だけ待たされる。
    child: Arc<Mutex<Option<Child>>>,
    reader: Option<JoinHandle<()>>,
}

impl PluginSource {
    /// プラグインを起動する。
    ///
    /// 起動できなくても `Err` にはしない。プラグインが 1 つ動かないことで
    /// デーモンの起動を止めない。バックオフ後に再試行される。
    pub fn spawn(name: impl Into<String>, config: PluginConfig) -> Self {
        let name = name.into();
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let counters = Arc::new(Counters::default());
        let stop = Arc::new(AtomicBool::new(false));

        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

        let reader = {
            let name = name.clone();
            let config = config.clone();
            let buffer = Arc::clone(&buffer);
            let counters = Arc::clone(&counters);
            let stop = Arc::clone(&stop);
            let child = Arc::clone(&child);
            std::thread::Builder::new()
                .name(format!("plugin-{name}"))
                .spawn(move || supervise(name, config, buffer, counters, stop, child))
                .ok()
        };

        if reader.is_none() {
            warn!(plugin = %name, "failed to spawn the supervisor thread");
        }

        Self {
            name,
            config,
            buffer,
            counters,
            stop,
            child,
            reader,
        }
    }

    fn origin(&self) -> ObservationOrigin {
        if self.counters.origin_is_file_open.load(Ordering::Relaxed) {
            ObservationOrigin::FileOpen
        } else {
            ObservationOrigin::ProcMaps
        }
    }
}

impl ObservationSource for PluginSource {
    fn collect(&mut self, time: u64, _scan_id: u64) -> Result<SourceOutput, Error> {
        let (messages, plugin_warnings) = {
            let mut guard = match self.buffer.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            (
                std::mem::take(&mut guard.messages),
                std::mem::take(&mut guard.warnings),
            )
        };

        let origin = self.origin();
        let mut events = Vec::with_capacity(messages.len());
        let mut dropped = 0u64;

        for message in messages {
            match to_event(message, origin, time) {
                Some(event) => events.push(event),
                // 変換できないものは取りこぼしとして数える。プラグインが
                // 相対パスを送り続けている、といった状況を数字で見せる。
                None => dropped += 1,
            }
        }

        let warnings = plugin_warnings
            .into_iter()
            .map(|message| ScanWarning::SourceFailed {
                source: self.name.clone(),
                reason: message,
            })
            .collect();

        self.counters
            .events_emitted
            .fetch_add(events.len() as u64, Ordering::Relaxed);
        if dropped > 0 {
            self.counters
                .events_dropped
                .fetch_add(dropped, Ordering::Relaxed);
        }

        Ok(SourceOutput { events, warnings })
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn stats(&self) -> Option<SourceStats> {
        let buffered = self.buffer.lock().map(|b| b.messages.len()).unwrap_or(0);
        Some(
            SourceStats {
                name: self.name.clone(),
                events_emitted: self.counters.events_emitted.load(Ordering::Relaxed),
                events_dropped: self.counters.events_dropped.load(Ordering::Relaxed),
                detail: Default::default(),
            }
            .with_detail("restarts", self.counters.restarts.load(Ordering::Relaxed))
            .with_detail("buffered", buffered as u64)
            .with_detail("warnings", self.counters.warnings.load(Ordering::Relaxed))
            .with_detail(
                "warnings_dropped",
                self.counters.warnings_dropped.load(Ordering::Relaxed),
            )
            .with_detail(
                "events_before_ready",
                self.counters.events_before_ready.load(Ordering::Relaxed),
            )
            .with_detail(
                "ready",
                u64::from(self.counters.ready.load(Ordering::Relaxed)),
            ),
        )
    }
}

impl std::fmt::Debug for PluginSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginSource")
            .field("name", &self.name)
            .field("command", &self.config.command)
            .field("ready", &self.counters.ready.load(Ordering::Relaxed))
            .field("restarts", &self.counters.restarts.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for PluginSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // 子を殺して stdout を閉じさせる。これがリーダースレッドを起こす。
        // 順序が逆（先に join）だと、子が自分から終わるまで戻らない。
        reap(&self.child);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

/// 走っている子プロセスがあれば止めて回収する。
///
/// **プロセスグループごと殺す。** 直接の子だけを殺すのでは足りない。プラグインが
/// 別のプロセスを起こしていると（シェルの薄いラッパは典型的にそうなる）、その孫が
/// 同じ stdout パイプの書き込み端を握ったまま生き残る。パイプが閉じないので
/// リーダースレッドの `lines()` は EOF を受け取れず、`join` が孫の寿命だけ待つ。
///
/// 実際にこれで詰まった: `sh -c 'echo ...; sleep 300'` を殺しても `sleep` が
/// 残り、`Drop` が 300 秒返らなかった。デーモンの停止がプラグインの寿命に
/// 引きずられることになる。
fn reap(slot: &Arc<Mutex<Option<Child>>>) {
    let child = {
        let mut guard = match slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.take()
    };
    let Some(mut child) = child else {
        return;
    };

    // `process_group(0)` で起動しているので、pgid は子の pid に等しい。
    let pid = child.id() as i32;
    if pid > 0 {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        // 失敗しても続ける。グループが既に消えているだけのことが多い。
        let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
    }
    // グループへの送信が効かなかった場合の保険。
    let _ = child.kill();
    // 回収しないとゾンビが残る。再起動を繰り返すプラグインで積み上がる。
    let _ = child.wait();
}

/// 子プロセスを起動し、死んだら起動し直し続ける。
fn supervise(
    name: String,
    config: PluginConfig,
    buffer: Arc<Mutex<Buffer>>,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
) {
    let mut backoff = BACKOFF_MIN;

    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        match run_once(&name, &config, &buffer, &counters, &stop, &child) {
            Ok(()) => debug!(plugin = %name, "plugin exited"),
            Err(err) => warn!(plugin = %name, ?err, "plugin failed"),
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }

        counters.restarts.fetch_add(1, Ordering::Relaxed);
        counters.ready.store(false, Ordering::Relaxed);

        // しばらく動いていたなら一過性の失敗とみなしてバックオフを戻す。
        // 起動直後に落ち続けるものだけを間引きたい。
        if started.elapsed() >= BACKOFF_MAX {
            backoff = BACKOFF_MIN;
        }
        warn!(plugin = %name, ?backoff, "restarting plugin");

        // 停止要求に素早く反応するため、待ちは細かく刻む。
        let deadline = Instant::now() + backoff;
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100).min(backoff));
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }

    debug!(plugin = %name, "plugin supervisor stopped");
}

/// 1 回起動して、stdout が終わるまで読む。
fn run_once(
    name: &str,
    config: &PluginConfig,
    buffer: &Arc<Mutex<Buffer>>,
    counters: &Arc<Counters>,
    stop: &Arc<AtomicBool>,
    slot: &Arc<Mutex<Option<Child>>>,
) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 自分のプロセスグループを持たせる。停止時にグループごと殺せるように
        // するため（`reap` 参照）。端末のシグナルがプラグインへ流れなくなる
        // 副作用もあるが、デーモンの子としては望ましい。
        .process_group(0);

    if let Some((uid, gid)) = config.drop_to {
        // gid を先に落とす。uid を先に落とすと gid を変える権限が無くなる。
        command.gid(gid).uid(uid);
    }

    let mut child = command.spawn()?;

    // stderr はデーモンのログへ転送する。プラグインの診断が消えると、
    // 「動かない」以上のことが分からなくなる。
    if let Some(stderr) = child.stderr.take() {
        let name = name.to_string();
        let _ = std::thread::Builder::new()
            .name(format!("plugin-{name}-err"))
            .spawn(move || {
                for line in BoundedLines::new(BufReader::new(stderr), MAX_LINE) {
                    match line {
                        Ok(Line::Text(line)) => warn!(plugin = %name, "{line}"),
                        Ok(Line::TooLong) => {
                            warn!(plugin = %name, "(stderr line too long, dropped)")
                        }
                        Ok(Line::NotUtf8) => {
                            warn!(plugin = %name, "(stderr line not UTF-8, dropped)")
                        }
                        Err(_) => break,
                    }
                }
            });
    }

    if let Some(mut stdin) = child.stdin.take() {
        let hello =
            serde_json::to_string(&Hello::observation_source()).map_err(std::io::Error::other)?;
        writeln!(stdin, "{hello}")?;
        stdin.flush()?;
        // 明示的に閉じる。プラグインが EOF を待って始まる作りでも進むように。
        drop(stdin);
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("plugin stdout was not captured"))?;

    // 読み始める前に共有する。ここより後で停止要求が来ても確実に殺せる。
    {
        let mut guard = match slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(child);
    }

    // ここより前に停止要求が来ていたら、`Drop` は空の `slot` を見て素通りし、
    // `join` で待っている。このまま読み始めると、何も書かないプラグインでは
    // `join` が返らない。`Drop` は `stop` を立ててから `slot` を取るので、
    // 上のロックを経たここでは確実に見える。
    if stop.load(Ordering::Relaxed) {
        reap(slot);
        return Ok(());
    }

    let result = read_messages(name, stdout, buffer, counters, stop);
    // Drop が先に取っていれば None。その場合は既に回収済み。
    reap(slot);
    result
}

fn read_messages(
    name: &str,
    stdout: impl std::io::Read,
    buffer: &Arc<Mutex<Buffer>>,
    counters: &Arc<Counters>,
    stop: &Arc<AtomicBool>,
) -> std::io::Result<()> {
    for line in BoundedLines::new(BufReader::new(stdout), MAX_LINE) {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let line = match line? {
            Line::Text(line) => line,
            // 1 行使えなくても接続ごと畳まない。壊れた JSON と同じく数えて次へ。
            bad @ (Line::TooLong | Line::NotUtf8) => {
                counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                debug!(plugin = %name, ?bad, "unusable line from plugin");
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }

        let message: PluginMessage = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(err) => {
                // 1 行壊れていても接続ごと畳まない。数えて次へ進む。
                counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                debug!(plugin = %name, ?err, "unparseable line from plugin");
                continue;
            }
        };

        match message {
            PluginMessage::Ready {
                name: reported,
                protocol,
                origin,
            } => {
                if protocol != PROTOCOL_VERSION {
                    // 版が違うものは受け取らない。読めたつもりで意味が違うと、
                    // 精度メトリクスが黙って狂う。
                    return Err(std::io::Error::other(format!(
                        "plugin speaks protocol {protocol}, daemon speaks {PROTOCOL_VERSION}"
                    )));
                }
                counters
                    .origin_is_file_open
                    .store(matches!(origin, PluginOrigin::FileOpen), Ordering::Relaxed);
                counters.ready.store(true, Ordering::Relaxed);
                info!(plugin = %name, reported = %reported, ?origin, "plugin ready");
            }
            PluginMessage::Warning { message } => {
                counters.warnings.fetch_add(1, Ordering::Relaxed);
                let mut guard = match buffer.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if guard.warnings.len() >= MAX_WARNINGS {
                    counters.warnings_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                // ログにはここで出す。`ScanWarning` は `ObsEnd` に載るが、
                // それを読んでログに出す消費者はいない。上限の内側だけ出すので、
                // 警告を連打するプラグインでもログは 1 サイクル 64 行まで。
                warn!(plugin = %name, "{message}");
                guard.warnings.push(message);
            }
            // `ready` の前は出所（origin）が決まっていない。仮の出所で記帳すると、
            // `file_open` のイベントが的中判定から漏れたり、その逆が起きたりする。
            _ if !counters.ready.load(Ordering::Relaxed) => {
                counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                counters.events_before_ready.fetch_add(1, Ordering::Relaxed);
                debug!(plugin = %name, "event before ready; dropped");
            }
            event => {
                let mut guard = match buffer.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                // 暴走したプラグインでメモリを食い潰さない。溢れた分は
                // 取りこぼしとして数え、数字として見えるようにする。
                if guard.messages.len() >= MAX_BUFFERED {
                    counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                guard.messages.push(event);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::ObservationEvent;

    /// 与えた行を出力して終わるプラグインを作る。
    ///
    /// スクリプトを**ファイルに書かない**。書いた直後に exec すると、他スレッドの
    /// `fork` がその書き込み用 fd を継承している窓で `ETXTBSY` になり、初回の起動が
    /// 失敗して再起動が 1 回数えられる（`restarts == 0` を見るテストが落ちた）。
    /// 予測器のテストと同じく `sh -c` に渡してファイルを介在させない。
    fn script_plugin(_dir: &std::path::Path, body: &str) -> PluginConfig {
        PluginConfig {
            command: std::path::PathBuf::from("/bin/sh"),
            args: vec!["-c".to_string(), body.to_string()],
            drop_to: None,
        }
    }

    /// プラグインが ready になるか、時間切れになるまで待つ。
    fn wait_ready(source: &PluginSource, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if source.counters.ready.load(Ordering::Relaxed) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn wait_buffered(source: &PluginSource, want: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if source.buffer.lock().map(|b| b.messages.len()).unwrap_or(0) >= want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_plugin_can_report_events() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.so");
        std::fs::write(&lib, vec![0u8; 2048]).unwrap();

        let config = script_plugin(
            dir.path(),
            &format!(
                r#"echo '{{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}}'
echo '{{"type":"exe_seen","path":"/usr/bin/demo","pid":7}}'
echo '{{"type":"map_seen","exe":"/usr/bin/demo","path":"{}","size":2048}}'
sleep 30"#,
                lib.display()
            ),
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(
            wait_ready(&source, Duration::from_secs(5)),
            "ready が来ない"
        );
        assert!(
            wait_buffered(&source, 2, Duration::from_secs(5)),
            "イベントが来ない"
        );

        let output = source.collect(11, 1).expect("collect");
        assert_eq!(output.events.len(), 2);
        assert!(output.warnings.is_empty());

        // ready で file_open を名乗ったので、的中判定に使える出所になる。
        let origins: Vec<_> = output
            .events
            .iter()
            .filter_map(|e| match e {
                ObservationEvent::MapSeen { origin, .. } => Some(*origin),
                _ => None,
            })
            .collect();
        assert_eq!(origins, vec![ObservationOrigin::FileOpen]);
    }

    #[test]
    fn the_declared_origin_decides_how_events_are_tagged() {
        // proc_maps を名乗ったプラグインのイベントは的中判定に使われない。
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"proc_maps"}'
echo '{"type":"map_seen","exe":"/usr/bin/demo","path":"/lib/x.so","size":64}'
sleep 30"#,
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(wait_ready(&source, Duration::from_secs(5)));
        assert!(wait_buffered(&source, 1, Duration::from_secs(5)));

        let output = source.collect(0, 1).expect("collect");
        match &output.events[0] {
            ObservationEvent::MapSeen { origin, .. } => {
                assert_eq!(*origin, ObservationOrigin::ProcMaps)
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_warning_from_the_plugin_reaches_the_scan_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
echo '{"type":"warning","message":"ring buffer overflow"}'
sleep 30"#,
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(wait_ready(&source, Duration::from_secs(5)));

        // 警告はイベントではないので、バッファ長ではなく warnings に現れる。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = source.collect(0, 1).expect("collect");
            if let Some(ScanWarning::SourceFailed { reason, .. }) = output.warnings.first() {
                assert_eq!(reason, "ring buffer overflow");
                break;
            }
            assert!(Instant::now() < deadline, "警告が届かない");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_broken_line_is_counted_and_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
echo 'this is not json'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":1}'
sleep 30"#,
        );

        let source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "後続が届く"
        );

        let stats = source.stats().expect("stats");
        assert!(stats.events_dropped >= 1, "壊れた行を数える: {stats:?}");
    }

    #[test]
    fn an_overlong_line_is_counted_and_reading_continues() {
        // 改行を送らずに書き続けるプラグインでメモリを伸ばさない。超えた行は
        // 捨てて数え、後続の行は普通に読む。
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            &format!(
                r#"echo '{{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}}'
head -c {} /dev/zero | tr '\0' a
echo
echo '{{"type":"exe_seen","path":"/usr/bin/demo","pid":1}}'
sleep 30"#,
                MAX_LINE + 1
            ),
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "長すぎる行の後の行が届かない"
        );

        let stats = source.stats().expect("stats");
        assert_eq!(
            stats.events_dropped, 1,
            "長すぎる行を 1 行と数える: {stats:?}"
        );
        assert_eq!(source.collect(0, 1).expect("collect").events.len(), 1);
        assert_eq!(
            source.counters.restarts.load(Ordering::Relaxed),
            0,
            "接続は畳まない"
        );
    }

    #[test]
    fn a_line_that_is_not_utf8_does_not_end_the_run() {
        // `lines()` はここで Err を返し、接続ごと畳んで再起動していた。
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
printf '\377\376\n'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":1}'
sleep 30"#,
        );

        let source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "UTF-8 でない行の後の行が届かない"
        );
        assert_eq!(source.counters.restarts.load(Ordering::Relaxed), 0);
        assert_eq!(source.stats().expect("stats").events_dropped, 1);
    }

    #[test]
    fn a_flood_of_warnings_is_capped_and_counted() {
        // 警告はイベントと別に溜まるので、イベントの上限は効かない。
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            &format!(
                r#"echo '{{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}}'
i=0
while [ $i -lt {} ]; do
  echo '{{"type":"warning","message":"w"}}'
  i=$((i + 1))
done
echo '{{"type":"exe_seen","path":"/usr/bin/demo","pid":1}}'
sleep 30"#,
                MAX_WARNINGS + 10
            ),
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "警告の後のイベントが届かない"
        );

        let output = source.collect(0, 1).expect("collect");
        assert_eq!(output.warnings.len(), MAX_WARNINGS);
        assert_eq!(
            source
                .stats()
                .expect("stats")
                .detail
                .get("warnings")
                .copied(),
            Some(MAX_WARNINGS as u64 + 10),
            "捨てた分も含めて受け取った数を数える"
        );
        assert_eq!(
            source
                .stats()
                .expect("stats")
                .detail
                .get("warnings_dropped")
                .copied(),
            Some(10)
        );
    }

    #[test]
    fn events_before_ready_are_dropped_and_counted() {
        // ready の前は出所が決まらない。仮の出所で記帳しない。
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"exe_seen","path":"/usr/bin/early","pid":1}'
echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":2}'
sleep 30"#,
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(wait_buffered(&source, 1, Duration::from_secs(5)));

        let output = source.collect(0, 1).expect("collect");
        match output.events.as_slice() {
            [ObservationEvent::ExeSeen { path, .. }] => {
                assert_eq!(&**path, std::path::Path::new("/usr/bin/demo"))
            }
            other => panic!("ready の後のイベントだけが残る: {other:?}"),
        }
        let stats = source.stats().expect("stats");
        assert_eq!(stats.events_dropped, 1, "{stats:?}");
        assert_eq!(stats.detail.get("events_before_ready").copied(), Some(1));
    }

    #[test]
    fn a_stop_requested_before_reading_does_not_wait_for_the_plugin() {
        // 回帰テスト: `Drop` が `slot` を見たのが子の格納より前だと、子は殺されず、
        // 何も書かないプラグインの stdout を読み続けて `join` が返らなかった。
        // 停止要求が先に立っている状態で `run_once` を直接呼んで再現する。
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let config = script_plugin(dir.path(), "exec sleep 300");
            let buffer = Arc::new(Mutex::new(Buffer::default()));
            let counters = Arc::new(Counters::default());
            let stop = Arc::new(AtomicBool::new(true));
            let slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
            let result = run_once("demo", &config, &buffer, &counters, &stop, &slot);
            let _ = done_tx.send((result.is_ok(), slot.lock().unwrap().is_none()));
        });

        let (ok, reaped) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("run_once が返らない（停止要求を見ずに読み始めている）");
        assert!(ok);
        assert!(reaped, "子を回収してから戻る");
    }

    #[test]
    fn a_protocol_mismatch_stops_the_run() {
        // 読めたつもりで意味が違うと精度メトリクスが黙って狂う。
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":99,"origin":"file_open"}'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":1}'
sleep 30"#,
        );

        let source = PluginSource::spawn("demo", config);
        // 版違いは失敗扱いなので再起動が起きる。ready にはならない。
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if source.counters.restarts.load(Ordering::Relaxed) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            source.counters.restarts.load(Ordering::Relaxed) > 0,
            "版違いのプラグインは受け入れない"
        );
        assert!(!source.counters.ready.load(Ordering::Relaxed));
    }

    #[test]
    fn a_plugin_that_exits_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'"#,
        );

        let source = PluginSource::spawn("demo", config);
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if source.counters.restarts.load(Ordering::Relaxed) >= 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("再起動されていない");
    }

    #[test]
    fn a_command_that_does_not_exist_does_not_stop_the_daemon() {
        // プラグインが 1 つ動かないことでデーモンの起動を止めない。
        let mut source = PluginSource::spawn(
            "absent",
            PluginConfig {
                command: std::path::PathBuf::from("/nonexistent/plugin"),
                args: Vec::new(),
                drop_to: None,
            },
        );

        let output = source.collect(0, 1).expect("collect は成功する");
        assert!(output.events.is_empty());
        assert!(source.stats().is_some());
    }

    #[test]
    fn dropping_the_source_stops_the_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
sleep 300"#,
        );

        let source = PluginSource::spawn("demo", config);
        assert!(wait_ready(&source, Duration::from_secs(5)));
        // Drop が返ってくること自体が検証。返らなければテストが時間切れになる。
        drop(source);
    }
}
