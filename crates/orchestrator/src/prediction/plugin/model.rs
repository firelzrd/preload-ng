#![forbid(unsafe_code)]

//! 外部プロセスを予測モデルとして使う。
//!
//! tick ごとに差分を送ってスコアを待つ。**応答が来なければ内蔵のモデルへ退避する**
//! ので、プラグインが落ちても止まらないし遅れもしない。
//!
//! # 退避は必ず見えるようにする
//!
//! プラグインが死んで内蔵の Markov が動いているのに気づかないと、利用者は自分の
//! モデルを評価しているつもりで `bench accuracy` の数字を読むことになる。
//! [`PredictorStatus`] に「設定した名前」と「実際に出した名前」を分けて載せ、
//! 食い違いを表に出す。
//!
//! # `learn` で送り、`predict` で受け取る
//!
//! tick はプラグインの学習材料でもあるので、`dopredict = false`（prefetch を
//! 止めている）の間も送り続ける。止めるとプラグインのモデルだけが観測の空白を
//! 挟むことになる。送った tick の答えを取りに行かないことはあるが、それは
//! こちらの都合なので `stale_responses` には数えない。
//!
//! # 退避先も学ばせる
//!
//! プラグインが走っている間も内蔵モデルに `learn` を通す。冷えた退避先に
//! 落ちるのでは退避の意味がない。永続化されるのも退避先の状態で、プラグインは
//! 自分の状態を自分で持つ。
//!
//! # 書き込みでも待たない
//!
//! tick は `learn` の中で同期的に送る。パイプへのブロッキング書き込みは、相手が
//! 読まなければバッファ（Linux で 64 KiB）が埋まったところで止まるので、入力を
//! 読まなくなったプラグイン 1 つで tick が返らなくなる（実測: running 2000 件の
//! tick で 1 回目の `learn` が戻らなかった）。stdin は非ブロッキングにして書き残しを
//! 持ち越し、1 サイクルかけて少しも読まれなかったらプラグインを畳む（`stalls`）。

use super::protocol::{
    DaemonMessage, PROTOCOL_VERSION, PluginMessage, ScoreVerdict, verify_scores,
};
use crate::domain::ExeKey;
use crate::plugin_io::{BoundedLines, Line};
use crate::prediction::model::{ModelContext, ModelState, PredictionModel, derive_map_scores};
use crate::prediction::types::Prediction;
use crate::stores::Stores;
use half::f16;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// プラグインの stdout の 1 行の上限。
///
/// `scores` は exe の数だけ要素を持つので、観測プラグインの行よりずっと長い。
/// 実測のモデル（exe 数千）で 1 MiB に届かない。改行を送らずに書き続ける
/// プラグインでメモリを伸ばさないための上限で、超えた行は捨てる。
const MAX_LINE: usize = 4 * 1024 * 1024;

/// リーダースレッドからの受信を溜めておく上限（メッセージ数）。
///
/// 埋まるとリーダーが読むのを止め、プラグインの書き込みが詰まる。溢れた分を
/// デーモンのメモリで受け止めない。tick ごとに `drain` するので、正常な
/// プラグインがここに届くことはない。
const MAX_QUEUED: usize = 8;

/// 書き残しがあるとき、応答を待つ合間に押し込む間隔。
const FLUSH_INTERVAL: Duration = Duration::from_millis(10);

/// 起動に失敗し続けるときの、試行の間隔の上限（tick 数）。
///
/// 起動は tick の中で同期的に行い、`ready` を返さないプラグインには毎回
/// `ready_timeout` だけ tick が止まる。失敗が続くたびに間隔を 1, 2, 4, … tick と
/// 倍にし、ここで頭打ちにする。既定の cycle（20 秒）で約 10 分に 1 回。
const MAX_SPAWN_INTERVAL: u32 = 32;

/// 予測モデルプラグインの起動設定。
#[derive(Debug, Clone)]
pub struct PluginModelConfig {
    pub command: PathBuf,
    pub args: Vec<String>,
    /// exec 前に降格するユーザ（uid, gid）。
    pub drop_to: Option<(u32, u32)>,
    /// 応答を待つ上限。既定は cycle の 1/4。
    ///
    /// これは tick 全体の予算を予測モデルが食い潰さないための上限であって、
    /// プラグインの応答時間の目安ではない。
    pub timeout: Duration,
    /// 起動して `ready` が返るまで待つ上限。
    ///
    /// [`timeout`](Self::timeout) と**別の量**。応答待ちは毎サイクル発生する
    /// 予算だが、起動待ちはプラグインが落ちたときだけの一度きり。同じ値を
    /// 共有させると、応答の予算を絞るほど起動しにくくなる — インタプリタ系の
    /// プラグインは import だけで応答予算を超えうる。
    ///
    /// 既定は `timeout` と同じにしてある。ここを長くすると、その分だけ tick が
    /// 止まる（起動待ちは tick の中で同期的に行われる）。
    pub ready_timeout: Duration,
}

/// どの予測モデルが実際に動いているか。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PredictorStatus {
    /// 設定で指定されたモデルの名前。
    pub configured: String,
    /// 直近の tick で実際にスコアを出した実装の名前。
    ///
    /// `configured` と違うなら退避している。消費側はこれを目立たせること。
    pub active: String,
    /// 退避した回数の累計。
    pub fallbacks: u64,
    /// 応答が間に合わなかった回数の累計。
    pub timeouts: u64,
    /// 求めた tick と違う応答を捨てた回数の累計。
    pub stale_responses: u64,
    /// 範囲外・相対パスとして落としたスコアの累計。
    pub rejected_scores: u64,
    /// プラグインが返した、モデルに存在しないパスの累計。
    pub unknown_paths: u64,
    /// 入力を 1 サイクル読まなかったプラグインを畳んだ回数の累計。
    pub stalls: u64,
}

pub struct PluginModel {
    config: PluginModelConfig,
    fallback: Box<dyn PredictionModel>,
    /// 走っているプラグイン。`None` なら次の tick で起動を試みる。
    running: Option<RunningPlugin>,
    /// 送ったが、まだ答えを受け取っていない tick。
    ///
    /// `learn` で立て、`predict` で下ろす。`predict` が呼ばれない tick
    /// （`dopredict = false`）では立ったまま次の `learn` に持ち越され、そこで
    /// 「自分で取りに行かなかった答え」として黙って捨てられる。
    pending: Option<u64>,
    status: PredictorStatus,
    /// 直前の起動失敗の理由。
    ///
    /// 起動は毎 tick 試みるので、毎回 `warn!` すると同じ行でログが埋まる。理由が
    /// 変わったときだけ `warn!` に出す。`debug!` だけだと、権限の降格に失敗して
    /// 一度も起動していないことに気づけない。
    last_spawn_error: Option<String>,
    /// 連続した起動失敗の回数。起動できたら 0 に戻る。
    spawn_failures: u32,
    /// 次に起動を試みるまでに見送る tick の数。
    spawn_skips: u32,
}

struct RunningPlugin {
    child: Child,
    outbox: Outbox,
    /// リーダースレッドからのメッセージ。
    rx: Receiver<PluginMessage>,
    name: String,
    /// 起動したときに見た `/proc/<pid>` の開始時刻。
    ///
    /// PID だけでは「今のその PID が自分が起動したやつだ」とは言えない。回収した
    /// PID は再利用される。開始時刻を添えておくと、後で殺そうとしたときに
    /// 別プロセスへ化けているのを見分けられる。
    start_time: Option<u64>,
}

impl PluginModel {
    pub fn new(config: PluginModelConfig, fallback: Box<dyn PredictionModel>) -> Self {
        let configured = config
            .command
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "plugin".to_string());
        Self {
            status: PredictorStatus {
                configured,
                active: fallback.name().to_string(),
                ..Default::default()
            },
            config,
            fallback,
            running: None,
            pending: None,
            last_spawn_error: None,
            spawn_failures: 0,
            spawn_skips: 0,
        }
    }

    pub fn status(&self) -> PredictorStatus {
        self.status.clone()
    }

    /// 内蔵のモデルで代替する。
    fn fall_back(&mut self, ctx: ModelContext<'_>, reason: &str) -> Prediction {
        self.status.fallbacks += 1;
        self.status.active = self.fallback.name().to_string();
        debug!(reason, "predictor fell back to the built-in implementation");
        self.fallback.predict(ctx)
    }

    /// プラグインが走っていなければ起動する。
    fn ensure_running(&mut self) {
        if self.running.is_some() {
            return;
        }
        if self.spawn_skips > 0 {
            self.spawn_skips -= 1;
            return;
        }
        match spawn(&self.config) {
            Ok(plugin) => {
                info!(plugin = %plugin.name, "predictor plugin started");
                self.running = Some(plugin);
                self.last_spawn_error = None;
                self.spawn_failures = 0;
            }
            Err(err) => {
                // 失敗が続くほど間隔を空ける（`MAX_SPAWN_INTERVAL`）。1 回目の
                // 失敗の直後は次の tick で試す。走っていたプラグインが落ちた
                // ときは失敗が 0 から数え直しなので、すぐに起動し直す。
                self.spawn_failures = self.spawn_failures.saturating_add(1);
                let interval = 1u32
                    .checked_shl(self.spawn_failures - 1)
                    .unwrap_or(u32::MAX)
                    .min(MAX_SPAWN_INTERVAL);
                self.spawn_skips = interval - 1;
                let reason = err.to_string();
                if self.last_spawn_error.as_deref() == Some(reason.as_str()) {
                    debug!(%reason, "predictor plugin could not be started");
                } else {
                    warn!(%reason, "predictor plugin could not be started; using the built-in predictor");
                    self.last_spawn_error = Some(reason);
                }
            }
        }
    }

    /// 溜まっている受信を捨てる。
    ///
    /// 前の tick で遅れて届いた答えが残っていると、今回の答えと取り違える。
    /// ただし `pending` に残っているもの（`predict` を呼ばなかった tick の答え）は
    /// こちらの都合で取りに行かなかっただけなので、プラグインの落ち度として
    /// 数えない。
    fn drain(&mut self) {
        let unconsumed = self.pending.take();
        let mut stale = 0u64;
        if let Some(plugin) = self.running.as_mut() {
            while let Ok(message) = plugin.rx.try_recv() {
                match message {
                    PluginMessage::Scores { scan_id, .. } => {
                        if Some(scan_id) != unconsumed {
                            stale += 1;
                        }
                    }
                    PluginMessage::Warning { message } => {
                        warn!(plugin = %plugin.name, "{message}");
                    }
                    PluginMessage::Ready { .. } => {}
                }
            }
        }
        self.status.stale_responses += stale;
    }

    /// tick を送る。送れたら `true`。
    ///
    /// 「送れた」は書き切れたことを意味しない。書き残しは `await_scores` の待ちの
    /// 合間と次の `send_tick` で押し込む。
    fn send_tick(&mut self, ctx: &ModelContext<'_>) -> bool {
        enum Outcome {
            Sent,
            /// 前の tick を読み進めてはいるが、まだ書き切れていない。
            Behind,
            Stalled,
            Failed(io::Error),
        }

        let outcome = {
            let Some(plugin) = self.running.as_mut() else {
                return false;
            };
            let outbox = &mut plugin.outbox;
            match outbox.flush() {
                Err(err) => Outcome::Failed(err),
                // 1 サイクルかけて 1 バイトも読まれなかった。入力を読んでいない。
                Ok(0) if !outbox.is_empty() => Outcome::Stalled,
                // 書き残しの後ろに積むと際限なく伸びる。この tick は送らない。
                Ok(_) if !outbox.is_empty() => Outcome::Behind,
                Ok(_) => match outbox.push(&build_tick(ctx)).and_then(|()| outbox.flush()) {
                    Ok(_) => Outcome::Sent,
                    Err(err) => Outcome::Failed(err),
                },
            }
        };

        match outcome {
            Outcome::Sent => true,
            Outcome::Behind => {
                debug!("predictor plugin has not read the previous tick yet; skipping this one");
                false
            }
            Outcome::Stalled => {
                self.status.stalls += 1;
                warn!("predictor plugin stopped reading its input; restarting it");
                self.stop_plugin();
                false
            }
            Outcome::Failed(err) => {
                warn!(?err, "failed to send tick to the predictor plugin");
                // `running = None` にするだけでは子プロセスを回収しない。生きたまま
                // 捨てられた子は later にゾンビとして積み上がり、孫は孤児になる。
                self.stop_plugin();
                false
            }
        }
    }

    /// プラグインを止めて回収し、`running` を空にする。
    ///
    /// `Option` を `None` にするだけの畳み方は禁止。`Child` は放置すると
    /// 終了後にゾンビとして残り、再起動を繰り返すプラグインではそれが積み上がる。
    fn stop_plugin(&mut self) {
        if let Some(plugin) = self.running.take() {
            reap(plugin);
        }
    }

    /// 送った tick の答えを待つ。取れなければ `None`。
    fn await_scores(&mut self, scan_id: u64) -> Option<Vec<(PathBuf, f32)>> {
        if self.pending != Some(scan_id) {
            return None;
        }
        self.pending = None;

        let timeout = self.config.timeout;
        let deadline = Instant::now() + timeout;
        let died = 'wait: {
            loop {
                let plugin = self.running.as_mut()?;
                let mut remaining = deadline.saturating_duration_since(Instant::now());
                // 書き残しがあれば待つ合間に押し込む。tick がパイプのバッファより
                // 大きくても、読んでいるプラグインには期限内に全部届く。
                if !plugin.outbox.is_empty() {
                    if let Err(err) = plugin.outbox.flush() {
                        warn!(?err, "failed to send tick to the predictor plugin");
                        break 'wait true;
                    }
                    if !plugin.outbox.is_empty() {
                        remaining = remaining.min(FLUSH_INTERVAL);
                    }
                }
                match plugin.rx.recv_timeout(remaining) {
                    Ok(PluginMessage::Scores { scan_id: got, exes }) => {
                        match verify_scores(scan_id, got, exes) {
                            ScoreVerdict::Accepted { exes, rejected } => {
                                self.status.rejected_scores += rejected as u64;
                                return Some(exes);
                            }
                            ScoreVerdict::StaleScanId { .. } => {
                                self.status.stale_responses += 1;
                                continue;
                            }
                        }
                    }
                    Ok(PluginMessage::Warning { message }) => {
                        warn!(plugin = %plugin.name, "{message}");
                        continue;
                    }
                    Ok(PluginMessage::Ready { .. }) => continue,
                    Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
                    Err(RecvTimeoutError::Timeout) => {
                        self.status.timeouts += 1;
                        // プラグインは畳まない。遅いだけなら次の tick で間に合う
                        // かもしれず、起動し直すほうが高くつく。
                        return None;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        warn!("predictor plugin exited");
                        break 'wait true;
                    }
                }
            }
        };
        if died {
            // 受信端が切れた・パイプが切れた = 子プロセスは終わっているか、もう
            // 話を聞かない。それでも回収しないとゾンビが残る。
            self.stop_plugin();
        }
        None
    }
}

impl PredictionModel for PluginModel {
    fn learn(&mut self, ctx: ModelContext<'_>) {
        // 退避先も学ばせる。冷えたモデルに落ちるのでは退避の意味がない。
        self.fallback.learn(ctx);

        self.ensure_running();
        self.drain();
        if self.send_tick(&ctx) {
            self.pending = Some(ctx.scan_id);
        }
    }

    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
        let Some(exes) = self.await_scores(ctx.scan_id) else {
            return self.fall_back(ctx, "no usable response");
        };
        let stores = ctx.stores;

        let mut exe_scores = FxHashMap::default();
        let mut unknown = 0u64;
        for (path, score) in exes {
            match stores.exes.id_by_key(&ExeKey::new(path)) {
                Some(id) => {
                    exe_scores.insert(id, f16::from_f32(score));
                }
                // モデルに無い exe。プラグインが独自に知っているものを返して
                // きても prefetch はできない。数えて捨てる。
                None => unknown += 1,
            }
        }
        self.status.unknown_paths += unknown;
        self.status.active = self
            .running
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| self.status.configured.clone());

        // プラグインは exe のスコアだけを返す。map への伝播は既定の式で行う。
        // `MapKey`（パス + オフセット + 長さ）を線に載せずに済ませるための
        // 契約で、重み付きの導出をしたいモデルは内蔵側で実装する。
        Prediction {
            map_scores: derive_map_scores(stores, &exe_scores),
            exe_scores,
        }
    }

    /// 永続化するのは**退避先の状態**。
    ///
    /// プラグインのモデルは別プロセスの持ち物で、デーモンからは中身が見えない。
    /// 保存する名前と版も退避先が名乗るので、プラグインを外しても内蔵モデルの
    /// 状態がそのまま読める。
    fn save_state(&self, stores: &Stores) -> ModelState {
        self.fallback.save_state(stores)
    }

    fn load_state(&mut self, state: ModelState, stores: &Stores) {
        self.fallback.load_state(state, stores);
    }

    fn name(&self) -> &str {
        &self.status.active
    }

    /// プラグインが走っているあいだは `None`。
    ///
    /// プラグインの状態は別プロセスにあり、数えようがない。退避先の数を出すと
    /// 「今のモデルはこれだけ覚えている」と読まれてしまう。退避しているときだけ
    /// 退避先の数が正しい答えになる。
    fn size(&self) -> Option<usize> {
        if self.running.is_some() {
            None
        } else {
            self.fallback.size()
        }
    }

    fn status(&self) -> Option<PredictorStatus> {
        Some(self.status.clone())
    }
}

impl std::fmt::Debug for PluginModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginModel")
            .field("status", &self.status)
            .field("running", &self.running.is_some())
            .finish()
    }
}

impl Drop for PluginModel {
    fn drop(&mut self) {
        self.stop_plugin();
    }
}

/// 走っているプラグインを止めて回収する。
fn reap(plugin: RunningPlugin) {
    reap_child(plugin.child, plugin.start_time);
}

/// 子プロセスをプロセスグループごと止めて回収する。
///
/// 観測プラグインと同じ理由（`observation::plugin::source::reap` 参照）。
/// 直接の子だけ殺すと、シェルラッパの孫がパイプを握ったまま残る。
///
/// ただし **killpg を撃つのは「まだ自分の子である」と確かめられたときだけ**。
/// `killpg(pgid)` は `pgid` を先頭とするグループ全員に届くので、その PID が
/// 別プロセスへ化けていれば無関係なプロセスグループを殺してしまう。
fn reap_child(mut child: Child, start_time: Option<u64>) {
    let pid = child.id();
    if group_is_still_ours(pid, start_time) {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
    }
    // グループへの送信が効かなかった場合の保険。未回収の子の PID は再利用され
    // ないので、自分の子への `kill` は安全なはず。上の検査とは別に送る。
    let _ = child.kill();
    // 回収しないとゾンビが残る。再起動を繰り返すプラグインで積み上がる。
    let _ = child.wait();
}

/// `/proc/<pid>/stat` の開始時刻（起動からのクロックティック）。
///
/// プロセスが無ければ `None`。PID だけでは同一性を確かめられない。回収した PID は
/// 再利用されるからだ。開始時刻を添えると、同じ PID に化けた別プロセスを
/// 見分けられる。
fn process_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // 2 番目のフィールド（comm）は空白も括弧も含みうる。最後の ')' から後ろを
    // 割るのがこのファイルの慣れた読み方。
    let tail = stat.rsplit_once(')')?.1;
    // tail の 0 番目が 3 番目のフィールド（state）。開始時刻は 22 番目なので 19。
    tail.split_whitespace().nth(19)?.parse().ok()
}

/// その PID がまだ「自分が起動したあのプロセス」かどうか。
///
/// 開始時刻が読めない（もう居ない）なら `false`。確認できない相手にシグナルを
/// 送らないほうが安全だ。
fn group_is_still_ours(pid: u32, recorded_start: Option<u64>) -> bool {
    match (recorded_start, process_start_time(pid)) {
        (Some(recorded), Some(current)) => {
            if recorded == current {
                return true;
            }
            warn!(
                pid,
                "this pid now belongs to a process started elsewhere; not signalling its process group"
            );
            false
        }
        _ => false,
    }
}

fn spawn(config: &PluginModelConfig) -> std::io::Result<RunningPlugin> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    if let Some((uid, gid)) = config.drop_to {
        // gid を先に落とす。uid を先だと gid を変える権限が無くなる。
        command.gid(gid).uid(uid);
    }

    let mut child = command.spawn()?;
    // 起動した直後に開始時刻を控えておく。後で killpg を撃つときの照合に使う。
    let start_time = process_start_time(child.id());
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("predictor plugin stdin was not captured"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("predictor plugin stdout was not captured"))?;

    let mut outbox = Outbox::new(stdin)?;
    // 空のパイプに数十バイト。書き残しが出ることはない。
    outbox.push(&DaemonMessage::hello())?;
    outbox.flush()?;

    // stderr はデーモンのログへ。プラグインの診断が消えると「動かない」以上の
    // ことが分からなくなる。
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("predictor-plugin-err".into())
            .spawn(move || {
                for line in BoundedLines::new(BufReader::new(stderr), MAX_LINE) {
                    match line {
                        Ok(Line::Text(line)) => warn!(target: "predictor_plugin", "{line}"),
                        Ok(bad) => warn!(target: "predictor_plugin", ?bad, "(stderr line dropped)"),
                        Err(_) => break,
                    }
                }
            });
    }

    let (tx, rx) = std::sync::mpsc::sync_channel(MAX_QUEUED);
    std::thread::Builder::new()
        .name("predictor-plugin".into())
        .spawn(move || {
            for line in BoundedLines::new(BufReader::new(stdout), MAX_LINE) {
                let line = match line {
                    Ok(Line::Text(line)) => line,
                    // 1 行使えなくても読み続ける。壊れた JSON と同じ扱い。
                    Ok(bad) => {
                        debug!(?bad, "unusable line from the predictor plugin");
                        continue;
                    }
                    Err(_) => return,
                };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<PluginMessage>(&line) {
                    // 送信先が消えていたら読むのをやめる。
                    Ok(message) => {
                        if tx.send(message).is_err() {
                            return;
                        }
                    }
                    Err(err) => debug!(?err, "unparseable line from the predictor plugin"),
                }
            }
        })?;

    // ready を待つ。ここで待つのは、版の不一致を最初の tick より前に検出する
    // ため。来なければ起動失敗として扱う。
    let name = match rx.recv_timeout(config.ready_timeout) {
        Ok(PluginMessage::Ready { name, protocol }) if protocol == PROTOCOL_VERSION => name,
        Ok(PluginMessage::Ready { protocol, .. }) => {
            reap_child(child, start_time);
            return Err(std::io::Error::other(format!(
                "predictor plugin speaks protocol {protocol}, daemon speaks {PROTOCOL_VERSION}"
            )));
        }
        Ok(other) => {
            reap_child(child, start_time);
            return Err(std::io::Error::other(format!(
                "predictor plugin sent {other:?} before ready"
            )));
        }
        Err(_) => {
            reap_child(child, start_time);
            return Err(std::io::Error::other(
                "predictor plugin did not become ready",
            ));
        }
    };

    Ok(RunningPlugin {
        child,
        outbox,
        rx,
        name,
        start_time,
    })
}

/// プラグインの stdin。書き込みでブロックしない（モジュール冒頭を参照）。
struct Outbox {
    stdin: ChildStdin,
    /// まだパイプに入っていないバイト列。
    pending: Vec<u8>,
}

impl Outbox {
    fn new(stdin: ChildStdin) -> io::Result<Self> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let flags = OFlag::from_bits_truncate(fcntl(&stdin, FcntlArg::F_GETFL)?);
        fcntl(&stdin, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        Ok(Self {
            stdin,
            pending: Vec::new(),
        })
    }

    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// 1 行積む。書くのは [`flush`](Self::flush)。
    fn push(&mut self, message: &DaemonMessage) -> io::Result<()> {
        serde_json::to_writer(&mut self.pending, message).map_err(io::Error::other)?;
        self.pending.push(b'\n');
        Ok(())
    }

    /// パイプが受け取るだけ書き、書いたバイト数を返す。
    ///
    /// パイプが埋まっていれば途中で戻る。相手が読み端を閉じていれば `EPIPE`。
    fn flush(&mut self) -> io::Result<usize> {
        let mut written = 0;
        while written < self.pending.len() {
            match self.stdin.write(&self.pending[written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => written += n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        self.pending.drain(..written);
        Ok(written)
    }
}

/// 送る差分を組み立てる。
fn build_tick(ctx: &ModelContext<'_>) -> DaemonMessage {
    let paths =
        |keys: &[ExeKey]| -> Vec<PathBuf> { keys.iter().map(|k| k.path().to_path_buf()).collect() };
    let ModelContext {
        stores,
        delta,
        scan_id,
        cycle,
    } = ctx;

    DaemonMessage::Tick {
        scan_id: *scan_id,
        model_time: stores.model_time,
        cycle_secs: cycle.as_secs(),
        running: stores
            .exes
            .iter()
            .filter(|(_, exe)| exe.running)
            .map(|(_, exe)| exe.key.path().to_path_buf())
            .collect(),
        started: paths(&delta.running_now),
        stopped: paths(&delta.stopped_now),
        new_exes: paths(&delta.new_exes),
        seen: paths(&delta.seen_exes),
    }
}

/// 送信側が消えた受信端。テストで「応答が来ない」を作るのに使う。
#[cfg(test)]
fn dead_receiver() -> Receiver<PluginMessage> {
    let (tx, rx) = std::sync::mpsc::channel();
    drop(tx);
    rx
}

#[cfg(test)]
#[allow(dead_code)]
fn assert_send<T: Send>() {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeId, MapSegment};
    use crate::observation::ModelDelta;
    use crate::stores::Stores;
    use std::sync::mpsc::TryRecvError;

    /// 固定のスコアを返すダミー。退避先として使う。
    #[derive(Debug, Default)]
    struct Fixed {
        name: &'static str,
        score: f32,
        /// `learn` が呼ばれた回数。退避先も学ぶことを確かめる。
        learned: usize,
    }

    impl Fixed {
        fn new(name: &'static str, score: f32) -> Self {
            Self {
                name,
                score,
                learned: 0,
            }
        }
    }

    impl PredictionModel for Fixed {
        fn learn(&mut self, _ctx: ModelContext<'_>) {
            self.learned += 1;
        }
        fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
            let exe_scores: FxHashMap<ExeId, f16> = ctx
                .stores
                .exes
                .iter()
                .map(|(id, _)| (id, f16::from_f32(self.score)))
                .collect();
            Prediction {
                map_scores: derive_map_scores(ctx.stores, &exe_scores),
                exe_scores,
            }
        }
        fn name(&self) -> &str {
            self.name
        }
        fn size(&self) -> Option<usize> {
            Some(self.learned)
        }
    }

    /// 1 tick 回して予測を返す。`learn` が先、`predict` が後という順番は
    /// エンジンの契約なので、テストでもそう呼ぶ。
    fn tick(model: &mut PluginModel, ctx: ModelContext<'_>) -> Prediction {
        model.learn(ctx);
        model.predict(ctx)
    }

    fn stores_with(exes: &[&str]) -> Stores {
        let mut stores = Stores::default();
        for path in exes {
            let id = stores.ensure_exe(ExeKey::new(*path));
            let map = stores.ensure_map(MapSegment::new(format!("{path}.so"), 0, 4096, 0));
            stores.attach_map(id, map);
        }
        stores
    }

    /// テスト用の文脈。`scan_id` は 1 固定で足りる（1 tick しか回さない）。
    fn ctx<'a>(stores: &'a Stores, delta: &'a ModelDelta) -> ModelContext<'a> {
        ModelContext {
            stores,
            delta,
            scan_id: 1,
            cycle: Duration::from_secs(20),
        }
    }

    fn config(command: &str, timeout_ms: u64) -> PluginModelConfig {
        PluginModelConfig {
            command: PathBuf::from(command),
            args: Vec::new(),
            drop_to: None,
            timeout: Duration::from_millis(timeout_ms),
            // 起動待ちは応答待ちと別にたっぷり取る。テストは並列に走るので、
            // シェルの起動が数百 ms かかることがある。ここを応答待ちと共有すると
            // 「応答が来ない」を検証したいテストが「起動が間に合わない」で
            // 落ちる（実際に落ちた）。
            ready_timeout: Duration::from_secs(10),
        }
    }

    /// 与えた本体をシェルに渡すプラグインを作る。
    ///
    /// スクリプトを**ファイルに書かない**。書いた直後に exec すると、他スレッドの
    /// `fork` がその書き込み用 fd を継承している窓で `ETXTBSY` になる。テストが
    /// 並列に走るとこれを踏み、「応答が来ない」を検証したいテストが
    /// 「起動できなかった」で落ちる（実際に 10 回に 1 回ほど落ちた）。
    /// `sh -c` に渡せばファイルが介在せず、競合そのものが消える。
    fn script(_dir: &std::path::Path, body: &str) -> PluginModelConfig {
        let mut config = config("/bin/sh", 3000);
        config.args = vec!["-c".to_string(), body.to_string()];
        config.timeout = Duration::from_secs(3);
        config
    }

    #[test]
    fn a_missing_command_falls_back_without_failing() {
        // プラグインが動かないことで予測が止まってはいけない。
        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(
            config("/nonexistent/predictor", 100),
            Box::new(Fixed::new("markov", 0.5)),
        );

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        assert_eq!(scores.len(), 1, "退避先のスコアが出る");
        assert_eq!(predictor.status().fallbacks, 1);
        assert_eq!(predictor.status().active, "markov");
        assert_ne!(
            predictor.status().configured,
            predictor.status().active,
            "食い違いが見えること"
        );
    }

    #[test]
    fn a_plugin_that_cannot_start_is_retried_with_backoff() {
        // 起動は tick の中で同期的に行う。ready を返さないプラグインに毎 tick
        // ready_timeout を払わないよう、失敗が続くほど試行の間隔を空ける。
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();
        let mut predictor = PluginModel::new(
            config("/nonexistent/predictor", 100),
            Box::new(Fixed::new("markov", 0.5)),
        );

        // 試行は tick 1, 2, 4, 8, … 。7 tick 回すと 3 回。
        for _ in 0..7 {
            tick(&mut predictor, ctx(&stores, &delta));
        }
        assert_eq!(predictor.spawn_failures, 3);
        assert_eq!(
            predictor.status().fallbacks,
            7,
            "見送った tick も退避先で埋める"
        );

        tick(&mut predictor, ctx(&stores, &delta));
        assert_eq!(predictor.spawn_failures, 4, "tick 8 で 4 回目");
    }

    #[test]
    fn the_spawn_interval_stops_growing_at_its_ceiling() {
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();
        let mut predictor = PluginModel::new(
            config("/nonexistent/predictor", 100),
            Box::new(Fixed::new("markov", 0.5)),
        );
        predictor.spawn_failures = 40;
        tick(&mut predictor, ctx(&stores, &delta));
        assert_eq!(predictor.spawn_skips, MAX_SPAWN_INTERVAL - 1);
    }

    #[test]
    fn a_plugin_that_answers_is_used() {
        let dir = tempfile::tempdir().unwrap();
        // hello を読み、ready を返し、tick ごとにスコアを返す。
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
while read -r line; do
  id=$(echo "$line" | sed -n 's/.*"scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.75]]}"
done"#,
        );

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        assert_eq!(
            scores.get(&id).copied().map(f16::to_f32),
            Some(0.75),
            "プラグインのスコアが使われる"
        );
        assert_eq!(predictor.status().fallbacks, 0);
        assert_eq!(predictor.status().active, "demo");
    }

    #[test]
    fn a_silent_plugin_times_out_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        // ready は返すが、tick には応答しない。
        let mut cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"slow","protocol":1}'
sleep 300"#,
        );
        cfg.timeout = Duration::from_millis(300);

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.25)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        assert_eq!(scores.get(&id).copied().map(f16::to_f32), Some(0.25));
        let status = predictor.status();
        assert_eq!(status.timeouts, 1, "status={status:?} model={predictor:?}");
        assert_eq!(status.fallbacks, 1, "status={status:?}");
    }

    /// running が `n` 件の差分。tick 1 回分の行がパイプのバッファ（64 KiB）を超える。
    fn big_delta(n: usize) -> ModelDelta {
        ModelDelta {
            running_now: (0..n)
                .map(|i| ExeKey::new(format!("/usr/lib/some/long/directory/name/binary-{i:06}")))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_plugin_that_stops_reading_does_not_block_the_tick() {
        // 回帰テスト: stdin へのブロッキング書き込みで、入力を読まないプラグインに
        // パイプのバッファが埋まると `learn` が戻らなかった。止まったときに
        // テストごと固まらないよう、別スレッドで回して時間で判定する。
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = script(
                dir.path(),
                r#"read _hello
echo '{"type":"ready","name":"deaf","protocol":1}'
exec sleep 300"#,
            );
            cfg.timeout = Duration::from_millis(200);
            let stores = stores_with(&["/usr/bin/a"]);
            let delta = big_delta(2000);
            let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

            let at = |scan_id| ModelContext {
                stores: &stores,
                delta: &delta,
                scan_id,
                cycle: Duration::from_secs(20),
            };
            tick(&mut predictor, at(1));
            let pid = predictor
                .running
                .as_ref()
                .expect("plugin is running")
                .child
                .id();
            tick(&mut predictor, at(2));
            let _ = done_tx.send((predictor.status(), pid, predictor.running.is_none()));
        });

        let (status, pid, stopped) = done_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("tick が返らない（stdin への書き込みでブロックしている）");
        assert_eq!(status.stalls, 1, "読まないプラグインは畳む: {status:?}");
        assert_eq!(
            status.fallbacks, 2,
            "どちらの tick も退避先で埋める: {status:?}"
        );
        assert!(stopped, "畳んだプラグインを持ち続けない");
        assert!(!alive(pid), "pid {pid} が生き残っている");
    }

    #[test]
    fn a_tick_larger_than_the_pipe_buffer_still_reaches_a_reading_plugin() {
        // 書き残しは応答を待つ合間に押し込む。読んでいるプラグインを畳まない。
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
while read -r line; do
  id=$(echo "$line" | sed -n 's/^{"type":"tick","scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.75]]}"
done"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = big_delta(2000);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let scores = tick(&mut predictor, ctx(&stores, &delta)).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        let status = predictor.status();
        assert_eq!(
            scores.get(&id).copied().map(f16::to_f32),
            Some(0.75),
            "プラグインのスコアが使われる: {status:?}"
        );
        assert_eq!(status.stalls, 0);
        assert_eq!(status.fallbacks, 0);
    }

    #[test]
    fn an_overlong_line_from_the_plugin_is_skipped() {
        // 上限を超えた行は捨て、続く応答は普通に受け取る。
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            &format!(
                r#"read _hello
echo '{{"type":"ready","name":"demo","protocol":1}}'
head -c {} /dev/zero | tr '\0' a
echo
while read -r line; do
  id=$(echo "$line" | sed -n 's/.*"scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.75]]}}"
done"#,
                MAX_LINE + 1
            ),
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        assert_eq!(
            scores.get(&id).copied().map(f16::to_f32),
            Some(0.75),
            "status={:?}",
            predictor.status()
        );
    }

    #[test]
    fn a_protocol_mismatch_is_refused_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"future","protocol":99}'
sleep 300"#,
        );

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let _ = tick(&mut predictor, ctx(&stores, &ModelDelta::default()));
        assert_eq!(
            predictor.status().active,
            "markov",
            "版が違うプラグインは使わない"
        );
        assert!(predictor.status().fallbacks >= 1);
    }

    #[test]
    fn unknown_paths_are_counted_not_scored() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
while read -r line; do
  id=$(echo "$line" | sed -n 's/.*"scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.5],[\"/not/in/model\",0.9]]}"
done"#,
        );

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.1)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        assert_eq!(scores.len(), 1, "モデルに無いパスは載らない");
        assert_eq!(predictor.status().unknown_paths, 1);
    }

    #[test]
    fn the_tick_message_carries_the_delta_as_paths() {
        let mut stores = stores_with(&["/usr/bin/a", "/usr/bin/b"]);
        let a = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        stores.exes.get_mut(a).unwrap().running = true;
        stores.model_time = 140;

        let delta = ModelDelta {
            new_exes: vec![ExeKey::new("/usr/bin/c")],
            running_now: vec![ExeKey::new("/usr/bin/a")],
            stopped_now: vec![ExeKey::new("/usr/bin/b")],
            seen_exes: vec![ExeKey::new("/usr/bin/a"), ExeKey::new("/usr/bin/git")],
            ..Default::default()
        };

        let context = ModelContext {
            stores: &stores,
            delta: &delta,
            scan_id: 9,
            cycle: Duration::from_secs(20),
        };
        match build_tick(&context) {
            DaemonMessage::Tick {
                scan_id,
                model_time,
                running,
                started,
                stopped,
                new_exes,
                cycle_secs,
                seen,
            } => {
                assert_eq!(scan_id, 9);
                assert_eq!(model_time, 140);
                assert_eq!(cycle_secs, 20, "サイクル長を伝えること");
                assert_eq!(running, vec![PathBuf::from("/usr/bin/a")]);
                assert_eq!(started, vec![PathBuf::from("/usr/bin/a")]);
                assert_eq!(stopped, vec![PathBuf::from("/usr/bin/b")]);
                assert_eq!(new_exes, vec![PathBuf::from("/usr/bin/c")]);
                // fanotify でしか見えない短命なプログラムも、使われたことは伝わる。
                assert_eq!(
                    seen,
                    vec![PathBuf::from("/usr/bin/a"), PathBuf::from("/usr/bin/git")]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_dead_channel_reports_disconnected_rather_than_hanging() {
        // リーダースレッドが終わっている状態。タイムアウトを待たずに畳む。
        let rx = dead_receiver();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(30)),
            Err(RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn try_recv_on_a_dead_channel_is_disconnected() {
        let rx = dead_receiver();
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    // ------------------------------------------------------------------
    // 子プロセスの回収（ゾンビ・孤児・PID 再利用）
    // ------------------------------------------------------------------

    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;

    /// このテストプロセスの子がまだ回収されていないか。
    ///
    /// 回収済み（または元から子ではない）なら `ECHILD` が返る。ゾンビとして
    /// 残っていれば `Exited` で回収できてしまう。生きたまま残っていれば
    /// `StillAlive`。
    fn unreaped(pid: u32) -> bool {
        match waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG)) {
            Err(nix::errno::Errno::ECHILD) => false,
            Ok(WaitStatus::StillAlive) => true,
            Ok(_) => true,
            Err(err) => panic!("waitpid({pid}): {err}"),
        }
    }

    /// その PID のプロセスがまだ居るか（ゾンビも含む）。
    fn alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn the_start_time_of_a_live_process_is_readable() {
        // `/proc/<pid>/stat` の 22 番目を取り違えると、生きている相手にも
        // 「別プロセスだ」と誤って killpg を撃たなくなる。読み方自体を試す。
        let me = std::process::id();
        assert!(
            process_start_time(me).is_some(),
            "自分の開始時刻が読めないと何も確かめられない"
        );
        assert_eq!(process_start_time(u32::MAX), None);
    }

    #[test]
    fn a_recycled_pid_is_never_signalled() {
        // killpg の前に「自分が起動したあのプロセスか」を確かめる検査そのもの。
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let start = process_start_time(pid).expect("a live child has a start time");
        assert!(
            group_is_still_ours(pid, Some(start)),
            "生きている自分の子は撃ってよい"
        );
        assert!(
            !group_is_still_ours(pid, Some(start + 1)),
            "開始時刻が違うなら別プロセス。撃ってはいけない"
        );
        assert!(
            !group_is_still_ours(pid, None),
            "開始時刻を控えていない（確認できない）なら撃たない"
        );

        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(process_start_time(pid), None, "回収すると PID は消える");
        assert!(
            !group_is_still_ours(pid, Some(start)),
            "消えた PID へは撃たない（再利用されているかもしれない）"
        );
    }

    #[test]
    fn dropping_the_model_reaps_a_running_plugin() {
        // 回帰テスト: `Drop` が `running` を手放すだけで、生きている子は
        // 回収されずにゾンビとして残っていた。
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
sleep 300"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();
        assert!(alive(pid));

        drop(predictor);

        assert!(!unreaped(pid), "pid {pid} が回収されずに残っている");
        assert!(!alive(pid), "pid {pid} が生き残っている");
    }

    #[test]
    fn a_broken_pipe_reaps_the_plugin_instead_of_orphaning_it() {
        // 回帰テスト: `send_tick` の失敗時に `running = None` するだけだと、
        // 生きた子プロセスを捨てることになる。
        let dir = tempfile::tempdir().unwrap();
        // ready を返した少し後に stdin を閉じる。閉じたあとの書き込みは
        // EPIPE になる。
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
sleep 0.4
exec 0<&-
sleep 300"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();

        // 相手が stdin を閉じるのを待つ（スクリプト側の 0.4 秒より長めに）。
        std::thread::sleep(Duration::from_millis(900));
        predictor.learn(ctx(&stores, &delta));

        assert!(predictor.running.is_none(), "パイプが切れたら畳む");
        assert!(!unreaped(pid), "pid {pid} が回収されずに残っている");
        assert!(!alive(pid), "pid {pid} が生き残っている");
    }

    #[test]
    fn a_plugin_that_exits_is_reaped_after_the_channel_closes() {
        // 子自身が終わり、受信端が切れた場合。終わっていても回収は必要。
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"gone","protocol":1}'
read _tick"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();

        let prediction = predictor.predict(ctx(&stores, &delta));
        assert!(
            prediction.exe_scores.values().all(|s| s.to_f32() == 0.5),
            "応答が無いので退避先が出る"
        );
        assert!(predictor.running.is_none());
        assert!(!unreaped(pid), "pid {pid} が回収されずに残っている");
    }

    #[test]
    fn killpg_still_takes_the_whole_process_group() {
        // 検査を強めた結果、killpg が効かなくなっていたら意味がない。
        // シェルの孫（同じプロセスグループの `sleep`）まで消えることを確かめる。
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild.pid");
        let body = format!(
            r#"read _hello
echo '{{"type":"ready","name":"demo","protocol":1}}'
sleep 30 &
echo $! > {}
sleep 300"#,
            marker.display()
        );
        let cfg = script(dir.path(), &body);
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();

        let mut grandchild = None;
        // `echo $! > file` はファイルを作ってから書く。その間に読むと空なので、
        // 読めただけでは抜けない（空を読んで諦め、テストが落ちたことがある）。
        for _ in 0..250 {
            grandchild = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            if grandchild.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let grandchild = grandchild.expect("the plugin wrote its child's pid");

        drop(predictor);

        assert!(!alive(pid), "子本体が消えていない");
        for _ in 0..50 {
            if !alive(grandchild) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("孫のプロセス {grandchild} が生き残っている（killpg が効いていない）");
    }
}
