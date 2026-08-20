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

use super::protocol::{
    DaemonMessage, PROTOCOL_VERSION, PluginMessage, ScoreVerdict, verify_scores,
};
use crate::domain::ExeKey;
use crate::prediction::model::{ModelContext, ModelState, PredictionModel, derive_map_scores};
use crate::prediction::types::Prediction;
use crate::stores::Stores;
use half::f16;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;
use tracing::{debug, info, warn};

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
}

struct RunningPlugin {
    child: Child,
    stdin: ChildStdin,
    /// リーダースレッドからのメッセージ。
    rx: Receiver<PluginMessage>,
    name: String,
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
        match spawn(&self.config) {
            Ok(plugin) => {
                info!(plugin = %plugin.name, "predictor plugin started");
                self.running = Some(plugin);
            }
            Err(err) => {
                // 毎 tick 起動を試みる。バックオフを置かないのは、tick 自体が
                // 既に間隔（既定 20 秒）を持っているため。
                debug!(?err, "predictor plugin could not be started");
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
    fn send_tick(&mut self, ctx: &ModelContext<'_>) -> bool {
        let tick = build_tick(ctx);
        let Some(plugin) = self.running.as_mut() else {
            return false;
        };
        if let Err(err) = send(&mut plugin.stdin, &tick) {
            warn!(?err, "failed to send tick to the predictor plugin");
            self.running = None;
            return false;
        }
        true
    }

    /// 送った tick の答えを待つ。取れなければ `None`。
    fn await_scores(&mut self, scan_id: u64) -> Option<Vec<(PathBuf, f32)>> {
        if self.pending != Some(scan_id) {
            return None;
        }
        self.pending = None;

        let timeout = self.config.timeout;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let plugin = self.running.as_mut()?;
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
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
                Err(RecvTimeoutError::Timeout) => {
                    self.status.timeouts += 1;
                    // プラグインは畳まない。遅いだけなら次の tick で間に合う
                    // かもしれず、起動し直すほうが高くつく。
                    return None;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    warn!("predictor plugin exited");
                    self.running = None;
                    return None;
                }
            }
        }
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
        if let Some(plugin) = self.running.take() {
            reap(plugin.child);
        }
    }
}

/// 子プロセスをプロセスグループごと止めて回収する。
///
/// 観測プラグインと同じ理由（`observation::plugin::source::reap` 参照）。
/// 直接の子だけ殺すと、シェルラッパの孫がパイプを握ったまま残る。
fn reap(mut child: Child) {
    let pid = child.id() as i32;
    if pid > 0 {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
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
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("predictor plugin stdin was not captured"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("predictor plugin stdout was not captured"))?;

    send(&mut stdin, &DaemonMessage::hello())?;

    // stderr はデーモンのログへ。プラグインの診断が消えると「動かない」以上の
    // ことが分からなくなる。
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("predictor-plugin-err".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    warn!(target: "predictor_plugin", "{line}");
                }
            });
    }

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("predictor-plugin".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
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
            reap(child);
            return Err(std::io::Error::other(format!(
                "predictor plugin speaks protocol {protocol}, daemon speaks {PROTOCOL_VERSION}"
            )));
        }
        Ok(other) => {
            reap(child);
            return Err(std::io::Error::other(format!(
                "predictor plugin sent {other:?} before ready"
            )));
        }
        Err(_) => {
            reap(child);
            return Err(std::io::Error::other(
                "predictor plugin did not become ready",
            ));
        }
    };

    Ok(RunningPlugin {
        child,
        stdin,
        rx,
        name,
    })
}

fn send(stdin: &mut ChildStdin, message: &DaemonMessage) -> std::io::Result<()> {
    let line = serde_json::to_string(message).map_err(std::io::Error::other)?;
    writeln!(stdin, "{line}")?;
    stdin.flush()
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
            } => {
                assert_eq!(scan_id, 9);
                assert_eq!(model_time, 140);
                assert_eq!(cycle_secs, 20, "サイクル長を伝えること");
                assert_eq!(running, vec![PathBuf::from("/usr/bin/a")]);
                assert_eq!(started, vec![PathBuf::from("/usr/bin/a")]);
                assert_eq!(stopped, vec![PathBuf::from("/usr/bin/b")]);
                assert_eq!(new_exes, vec![PathBuf::from("/usr/bin/c")]);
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
}
