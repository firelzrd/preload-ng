//! 予測精度の学習曲線を採る。
//!
//! 隔離したデーモンを起動し、決まった順序でアプリを繰り返し起動して、各周回の
//! precision / recall を status ソケットから読む。
//!
//! # なぜ学習曲線なのか
//!
//! 最終的な精度だけを見ると、「立ち上がりが速くなった」変更と「上限が上がった」
//! 変更の区別がつかない。両者は別の性質で、前者は再起動直後の体験に効き、後者は
//! 定常状態に効く。周回ごとの値を残せば、どちらが動いたかを後から言える。
//!
//! # 何を測っていないか
//!
//! ここで出るのは合成ワークロードでの値であり、実際の利用の精度ではない。
//! 決まった順序を繰り返すので、実利用より当てやすい。**変更の前後を比べるための
//! 相対指標**として使うもので、絶対値に意味を持たせてはいけない。

use crate::stats::Summary;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 1 周回の観測。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Round {
    pub round: usize,
    pub scan_id: u64,
    pub precision: f32,
    pub recall: f32,
    /// 実行形式の open に限った recall。open されただけのファイルは実行形式しか
    /// 学習しないので、学習の範囲での的中率はこちら。この欄を持たない古い記録は 0。
    #[serde(default)]
    pub recall_executable: f32,
    pub hits: u64,
    pub prefetched: u64,
    pub covered_opens: u64,
    pub eligible_opens: u64,
    pub scored_maps: usize,
    pub planned_maps: usize,
    pub fetched_bytes: u64,
    pub tick_millis: f64,
}

pub struct Outcome {
    pub rounds: Vec<Round>,
    pub notes: Vec<String>,
}

impl Outcome {
    /// 全周回の precision。ローリング集計なので後半ほど安定する。
    pub fn precision_summary(&self) -> Option<Summary> {
        Summary::from_samples(
            &self
                .rounds
                .iter()
                .map(|r| f64::from(r.precision))
                .collect::<Vec<_>>(),
        )
    }

    pub fn recall_summary(&self) -> Option<Summary> {
        Summary::from_samples(
            &self
                .rounds
                .iter()
                .map(|r| f64::from(r.recall))
                .collect::<Vec<_>>(),
        )
    }

    pub fn tick_summary(&self) -> Option<Summary> {
        Summary::from_samples(
            &self
                .rounds
                .iter()
                .map(|r| r.tick_millis)
                .collect::<Vec<_>>(),
        )
    }

    /// 最後の 1/3 の平均 recall。立ち上がりを除いた定常値の目安。
    pub fn settled_recall(&self) -> Option<f32> {
        if self.rounds.is_empty() {
            return None;
        }
        let start = self.rounds.len() * 2 / 3;
        let tail = &self.rounds[start..];
        Some(tail.iter().map(|r| r.recall).sum::<f32>() / tail.len() as f32)
    }

    /// 最後の 1/3 の平均の実行形式 recall（[`Round::recall_executable`]）。
    pub fn settled_recall_executable(&self) -> Option<f32> {
        if self.rounds.is_empty() {
            return None;
        }
        let start = self.rounds.len() * 2 / 3;
        let tail = &self.rounds[start..];
        Some(tail.iter().map(|r| r.recall_executable).sum::<f32>() / tail.len() as f32)
    }
}

pub struct Options {
    pub daemon: PathBuf,
    pub config: PathBuf,
    pub socket: PathBuf,
    pub rounds: usize,
    /// 1 周で起動するアプリ。順序は毎周同じにする（Markov が学習できるように）。
    pub apps: Vec<PathBuf>,
    /// 1 周のあとに待つ時間。cycle より長くしないと tick が挟まらない。
    pub settle: Duration,
}

/// デーモンを起動し、ワークロードを回し、周回ごとの精度を採る。
pub fn run(options: &Options) -> Result<Outcome> {
    if options.apps.is_empty() {
        bail!("no applications to run; the workload would measure nothing");
    }
    if options.rounds == 0 {
        bail!("rounds must be at least 1");
    }

    // 前回の残骸があると bind に失敗する。デーモン側も片付けるが、こちらでも
    // 消しておくと失敗の原因を 1 つ減らせる。
    let _ = std::fs::remove_file(&options.socket);

    let mut daemon = Daemon::start(options)?;
    let mut rounds = Vec::with_capacity(options.rounds);
    let mut notes = Vec::new();
    let mut predictor = None;

    for round in 1..=options.rounds {
        for app in &options.apps {
            // 失敗しても止めない。1 つ起動できないアプリのために計測全体を
            // 捨てるより、記録して続けるほうがよい。
            if let Err(err) = run_once(app) {
                notes.push(format!("round {round}: {} failed: {err}", app.display()));
            }
        }
        std::thread::sleep(options.settle);

        match daemon.sample() {
            Ok(sample) => {
                predictor = sample.predictor.clone().or(predictor);
                rounds.push(sample.into_round(round));
            }
            Err(err) => notes.push(format!("round {round}: could not read status: {err}")),
        }
    }

    daemon.stop();

    if let Some(p) = predictor.filter(|p| p.fallbacks > 0) {
        notes.push(format!(
            "predictor {} fell back to {} in {} cycles (last active: {}); \
             these numbers are partly or wholly the built-in predictor's",
            p.configured, p.active, p.fallbacks, p.active
        ));
    }

    if rounds.is_empty() {
        bail!(
            "no rounds produced a status sample. The daemon may not have started; \
             check that the binary path and config are correct."
        );
    }

    Ok(Outcome { rounds, notes })
}

fn run_once(app: &Path) -> Result<()> {
    let status = Command::new(app)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        bail!("exited with {status}");
    }
    Ok(())
}

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn start(options: &Options) -> Result<Self> {
        let child = Command::new(&options.daemon)
            .arg("--config")
            .arg(&options.config)
            .arg("--status-socket")
            .arg(&options.socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to start {}", options.daemon.display()))?;

        let mut daemon = Self {
            child,
            socket: options.socket.clone(),
        };

        // ソケットが現れるまで待つ。fanotify のマウント列挙があるので即座では
        // ないが、待ち続けても仕方ないので上限を切る。
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if daemon.socket.exists() && UnixStream::connect(&daemon.socket).is_ok() {
                return Ok(daemon);
            }
            if let Ok(Some(status)) = daemon.child.try_wait() {
                bail!("daemon exited during startup with {status}");
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        daemon.stop();
        bail!(
            "daemon did not open {} within 30s. Run it by hand to see why \
             (it needs root for fanotify).",
            options.socket.display()
        )
    }

    fn sample(&mut self) -> Result<Sample> {
        let stream = UnixStream::connect(&self.socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        if line.trim().is_empty() {
            bail!("daemon sent an empty status line");
        }
        serde_json::from_str(&line).context("failed to parse the status snapshot")
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// スナップショットのうちこのベンチが使う部分だけを取り出す。
///
/// `StatusSnapshot` をそのまま deserialize すると、スキーマが増えるたびに
/// ここも直す必要が出る。必要なフィールドだけ拾えば無関係な変更に影響されない。
#[derive(Debug, Deserialize)]
struct Sample {
    scan_id: u64,
    counts: SampleCounts,
    prefetch: SamplePrefetch,
    accuracy: SampleAccuracy,
    timings: SampleTimings,
    /// 予測プラグインを使ったときだけ載る。古いデーモンは送らない。
    #[serde(default)]
    predictor: Option<SamplePredictor>,
}

/// 実際にどの予測器が動いたか。
///
/// プラグインが起動できないと、デーモンは黙って組み込みの予測器へ退避する。
/// これを見ないと、プラグインの数字のつもりで組み込みの数字を読むことになる
/// （実際に、実行権限のないプラグインで 1 回そうなった）。
#[derive(Debug, Clone, Deserialize)]
struct SamplePredictor {
    configured: String,
    active: String,
    fallbacks: u64,
}

#[derive(Debug, Deserialize)]
struct SampleCounts {
    scored_maps: usize,
}

#[derive(Debug, Deserialize)]
struct SamplePrefetch {
    planned_maps: usize,
    fetched_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct SampleAccuracy {
    precision: f32,
    recall: f32,
    /// 古いデーモンは送らない。
    #[serde(default)]
    recall_executable: f32,
    hits: u64,
    prefetched: u64,
    covered_opens: u64,
    eligible_opens: u64,
}

#[derive(Debug, Deserialize)]
struct SampleTimings {
    total: SerdeDuration,
}

#[derive(Debug, Deserialize)]
struct SerdeDuration {
    secs: u64,
    nanos: u32,
}

impl SerdeDuration {
    fn millis(&self) -> f64 {
        self.secs as f64 * 1000.0 + f64::from(self.nanos) / 1e6
    }
}

impl Sample {
    fn into_round(self, round: usize) -> Round {
        Round {
            round,
            scan_id: self.scan_id,
            precision: self.accuracy.precision,
            recall: self.accuracy.recall,
            recall_executable: self.accuracy.recall_executable,
            hits: self.accuracy.hits,
            prefetched: self.accuracy.prefetched,
            covered_opens: self.accuracy.covered_opens,
            eligible_opens: self.accuracy.eligible_opens,
            scored_maps: self.counts.scored_maps,
            planned_maps: self.prefetch.planned_maps,
            fetched_bytes: self.prefetch.fetched_bytes,
            tick_millis: self.timings.total.millis(),
        }
    }
}

/// ベンチ用の設定ファイルを書く。
///
/// 実運用の設定を汚さないよう、状態 DB も一時ディレクトリへ置く。`cycle` を
/// 短くするのは、周回あたり必ず tick が挟まるようにするため。
///
/// `predictor` を渡すと、その予測プラグイン（コマンドと引数）を使う。組み込みの
/// Markov と同じワークロードで比べるため。
pub fn write_config(
    dir: &Path,
    cycle_secs: u64,
    predictor: Option<(&Path, &[String])>,
) -> Result<PathBuf> {
    let state = dir.join("state.db");
    let path = dir.join("config.toml");
    let mut file = std::fs::File::create(&path)?;
    write!(
        file,
        "[model]\ncycle = {cycle_secs}\n\n\
         [system]\nprefetch_concurrency = 1\nstatus_socket = true\n\n\
         [persistence]\nstate_path = {:?}\n",
        state.display().to_string()
    )?;
    if let Some((command, args)) = predictor {
        write!(
            file,
            "\n[system.predictor]\ncommand = {:?}\nargs = {:?}\n",
            command.display().to_string(),
            args
        )?;
    }
    Ok(path)
}

pub fn render(outcome: &Outcome) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{:>5} {:>7} {:>11} {:>9} {:>9} {:>13} {:>15} {:>10} {:>10}\n",
        "round", "tick", "precision", "recall", "exec", "hits", "covered", "cand", "tick (ms)"
    ));
    out.push_str(&"-".repeat(102));
    out.push('\n');

    for r in &outcome.rounds {
        out.push_str(&format!(
            "{:>5} {:>7} {:>10.1}% {:>8.1}% {:>8.1}% {:>6}/{:<6} {:>7}/{:<7} {:>10} {:>10.1}\n",
            r.round,
            r.scan_id,
            r.precision * 100.0,
            r.recall * 100.0,
            r.recall_executable * 100.0,
            r.hits,
            r.prefetched,
            r.covered_opens,
            r.eligible_opens,
            r.scored_maps,
            r.tick_millis,
        ));
    }

    if let Some(settled) = outcome.settled_recall() {
        out.push_str(&format!(
            "\nsettled recall (last third): {:.1}%\n",
            settled * 100.0
        ));
    }
    if let Some(settled) = outcome.settled_recall_executable() {
        out.push_str(&format!(
            "settled executable recall (last third): {:.1}%\n",
            settled * 100.0
        ));
    }

    for note in &outcome.notes {
        out.push_str(&format!("note: {note}\n"));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(n: usize, precision: f32, recall: f32) -> Round {
        Round {
            round: n,
            scan_id: n as u64,
            precision,
            recall,
            recall_executable: 0.0,
            hits: 1,
            prefetched: 2,
            covered_opens: 3,
            eligible_opens: 4,
            scored_maps: 10,
            planned_maps: 5,
            fetched_bytes: 1024,
            tick_millis: 30.0,
        }
    }

    #[test]
    fn settled_recall_uses_the_last_third() {
        // 立ち上がりを含めると、学習が速くなった変更と上限が上がった変更の
        // 区別がつかなくなる。
        let outcome = Outcome {
            rounds: vec![
                round(1, 0.0, 0.0),
                round(2, 0.1, 0.1),
                round(3, 0.2, 0.2),
                round(4, 0.5, 0.6),
                round(5, 0.5, 0.6),
                round(6, 0.5, 0.6),
            ],
            notes: Vec::new(),
        };
        let settled = outcome.settled_recall().unwrap();
        assert!((settled - 0.6).abs() < 1e-6, "got {settled}");
    }

    #[test]
    fn an_empty_outcome_has_no_summaries() {
        let outcome = Outcome {
            rounds: Vec::new(),
            notes: Vec::new(),
        };
        assert!(outcome.settled_recall().is_none());
        assert!(outcome.precision_summary().is_none());
    }

    #[test]
    fn summaries_cover_every_round() {
        let outcome = Outcome {
            rounds: (1..=5).map(|n| round(n, 0.4, 0.3)).collect(),
            notes: Vec::new(),
        };
        assert_eq!(outcome.precision_summary().unwrap().samples, 5);
        assert_eq!(outcome.recall_summary().unwrap().samples, 5);
        assert_eq!(outcome.tick_summary().unwrap().median, 30.0);
    }

    #[test]
    fn render_shows_every_round_and_the_settled_value() {
        let outcome = Outcome {
            rounds: vec![round(1, 0.0, 0.0), round(2, 0.5, 0.6), round(3, 0.5, 0.6)],
            notes: vec!["something was skipped".into()],
        };
        let table = render(&outcome);
        assert!(table.contains("settled recall"), "{table}");
        assert_eq!(
            table
                .lines()
                .filter(|l| l.trim_start().starts_with(char::is_numeric))
                .count(),
            3,
            "周回ごとに 1 行\n{table}"
        );
        assert!(table.contains("note: something was skipped"), "{table}");
    }

    #[test]
    fn a_status_snapshot_parses_into_a_sample() {
        // フィールドを増やしても壊れないこと（必要な分だけ拾う）。
        let json = r#"{
            "schema_version": 2, "app_version": "0.3.4", "scan_id": 42,
            "model_time": 100, "uptime": {"secs":1,"nanos":0},
            "cycle": {"secs":5,"nanos":0}, "backend": "readahead",
            "counts": {"exes":1,"maps":2,"model_entries":3,"active_exes":4,
                       "scored_maps":77,"new_exes":0,"new_maps":0},
            "memory": null,
            "timings": {"scan":{"secs":0,"nanos":1000000},
                        "update":{"secs":0,"nanos":0},
                        "learn":{"secs":0,"nanos":0},
                        "predict":{"secs":0,"nanos":0},
                        "plan":{"secs":0,"nanos":0},
                        "prefetch":{"secs":0,"nanos":0},
                        "total":{"secs":0,"nanos":29200000}},
            "prefetch": {"planned_maps":13,"issued_maps":13,"total_bytes":0,
                         "fetched_bytes":4096,"skipped_cached_bytes":0,"failures":0},
            "accuracy": {"available":true,"precision":0.75,"recall":0.5,"hits":3,
                         "prefetched":4,"covered_opens":5,"eligible_opens":10,
                         "io_performed":true,"wasted_bytes":0,"precision_history":[]},
            "top_exes": [], "admission": null, "fanotify": null,
            "an_unknown_future_field": 123
        }"#;

        let sample: Sample = serde_json::from_str(json).expect("parse");
        let round = sample.into_round(7);
        assert_eq!(round.round, 7);
        assert_eq!(round.scan_id, 42);
        assert_eq!(round.precision, 0.75);
        assert_eq!(round.scored_maps, 77);
        assert_eq!(round.planned_maps, 13);
        assert_eq!(round.fetched_bytes, 4096);
        assert!(
            (round.tick_millis - 29.2).abs() < 1e-9,
            "{}",
            round.tick_millis
        );
    }

    #[test]
    fn generated_config_points_at_the_temp_state_db() {
        // 実運用の状態 DB を汚さないこと。
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(dir.path(), 5, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("cycle = 5"), "{text}");
        assert!(
            text.contains(dir.path().to_str().unwrap()),
            "state_path が一時ディレクトリを指していない:\n{text}"
        );
        assert!(!text.contains("predictor"), "{text}");
    }

    #[test]
    fn a_predictor_plugin_goes_into_the_generated_config() {
        let dir = tempfile::tempdir().unwrap();
        let args = vec!["--record".to_string(), "/tmp/t.ndjson".to_string()];
        let path = write_config(dir.path(), 5, Some((Path::new("/opt/delta.py"), &args))).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[system.predictor]"), "{text}");
        assert!(text.contains(r#"command = "/opt/delta.py""#), "{text}");
        assert!(
            text.contains(r#"args = ["--record", "/tmp/t.ndjson"]"#),
            "{text}"
        );
    }
}
