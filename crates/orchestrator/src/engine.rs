#![forbid(unsafe_code)]

use crate::clock::Clock;
use crate::domain::{ExeKey, MapSegment, MemStat};
use crate::error::Error;
use crate::metrics::{AccuracyConfig, AccuracyTracker};
use crate::observation::{AdmissionPolicy, ModelDelta, ModelUpdater, ObservationEvent, Scanner};
use crate::persistence::{
    ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta, StateRepository,
    StateSnapshot, StoresSnapshot,
};
use crate::prediction::{ModelContext, Prediction, PredictionModel};
use crate::prefetch::{PrefetchPlan, PrefetchPlanner, PrefetchReport, Prefetcher, ResidencyCache};
use crate::status::{
    DEFAULT_TOP_N, SnapshotInput, StatusSnapshot, TickTimings, build_snapshot, planned_records,
    resident_paths,
};
use crate::stores::Stores;
use config::Config;
use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

pub struct Services {
    pub scanner: Box<dyn Scanner + Send + Sync>,
    pub admission: Box<dyn AdmissionPolicy + Send + Sync>,
    pub updater: Box<dyn ModelUpdater + Send + Sync>,
    pub model: Box<dyn PredictionModel + Send>,
    pub planner: Box<dyn PrefetchPlanner + Send + Sync>,
    pub prefetcher: Box<dyn Prefetcher + Send + Sync>,
    pub repo: Box<dyn StateRepository + Send + Sync>,
    pub clock: Box<dyn Clock + Send + Sync>,
}

pub struct ReloadBundle {
    pub config: Config,
    pub admission: Box<dyn AdmissionPolicy + Send + Sync>,
    pub updater: Box<dyn ModelUpdater + Send + Sync>,
    pub model: Box<dyn PredictionModel + Send>,
    pub planner: Box<dyn PrefetchPlanner + Send + Sync>,
    pub prefetcher: Box<dyn Prefetcher + Send + Sync>,
}

/// 起動時 prune が消したものの要約。件数と、`info!` に出す例（先頭 5 件）。
///
/// 全件は `debug!` に出してある。info レベルの journald には例だけ出し、
/// 必要なら `-v` で全パスを追えるようにする。
///
/// exe は数えない。[`PreloadEngine::prune_missing`] は map しか消さないため、
/// 記録すべき exe は常に 0 になる。
struct StartupPrune {
    maps: usize,
    example_maps: Vec<Arc<Path>>,
}

impl StartupPrune {
    fn is_empty(&self) -> bool {
        self.maps == 0
    }
}

pub enum ControlEvent {
    Reload(Box<ReloadBundle>),
    DumpStatus,
    SaveNow,
}

/// サイクルを回す途中で起きた一時的な失敗の累計。
///
/// デーモンは 1 サイクルの失敗で終わらせてはいけない。観測の 1 回分の読み取り
/// 失敗や保存の 1 回の I/O エラーは、次のサイクルでは直っていることのほうが多い。
/// 何より prefetch が止まるほうが利用者に痛い。だから落とさずに数える。
///
/// 数えるだけだと「いつから壊れているか」が分からないのでログにも出す。連続失敗の
/// 1 回目は `error!`、そのあとは 100 回に 1 回 `error!`、他は `debug!` に落とす。
/// 毎サイクル `error!` を出すと、他のエラーが埋もれる。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuntimeFailures {
    /// `tick` の途中で失敗した累計。
    pub ticks: u64,
    /// 状態の保存に失敗した累計（自動保存・手動保存・終了時保存を合わせて）。
    pub saves: u64,
    /// 制御要求の処理に失敗した累計。
    pub controls: u64,
    /// 失敗が続いている tick の数。成功時に 0 に戻る。
    pub consecutive_ticks: u64,
}

#[derive(Debug, Clone)]
pub struct TickReport {
    pub scan_id: u64,
    pub model_delta: ModelDelta,
    pub prediction: crate::prediction::PredictionSummary,
    pub prefetch: PrefetchReport,
    pub memstat: Option<MemStat>,
}

pub struct PreloadEngine {
    config: Config,
    services: Services,
    stores: Stores,
    scan_id: u64,
    last_save: Instant,
    started_at: Instant,
    /// 最新のスナップショットを配る。`watch` を選ぶのは、消費者が最新値だけを
    /// 必要とし、遅い消費者がエンジンを詰まらせてはいけないため。購読者が
    /// 0 人でも送信は成功するので、TUI を使わない通常運転に費用がかからない。
    status_tx: watch::Sender<StatusSnapshot>,
    accuracy: AccuracyTracker,
    /// 「もう載っている」と分かったマップの記憶。毎 tick の再確認を省くため。
    residency: ResidencyCache,
    /// 直前の tick で計画が丸ごと失敗していたか。状態の変わり目だけ報告するため。
    prefetch_all_failed: bool,
    /// サイクルの途中で起きた一時的な失敗の累計。[`RuntimeFailures`] を参照。
    failures: RuntimeFailures,
}

impl PreloadEngine {
    /// Create a new engine with empty state. No persistence is read.
    pub async fn new(config: Config, services: Services) -> Result<Self, Error> {
        Ok(Self {
            status_tx: watch::Sender::new(StatusSnapshot::default()),
            accuracy: AccuracyTracker::new(AccuracyConfig::default()),
            residency: ResidencyCache::new(config.system.residency_ttl_cycles),
            config,
            services,
            stores: Stores::default(),
            scan_id: 0,
            last_save: Instant::now(),
            started_at: Instant::now(),
            prefetch_all_failed: false,
            failures: RuntimeFailures::default(),
        })
    }

    /// Load state from the configured repository and build the engine.
    pub async fn load(config: Config, mut services: Services) -> Result<Self, Error> {
        let snapshot = services.repo.load().await?;
        let mut state = snapshot.state;
        // モデルの状態は観測の記帳と別に扱う。名前と版が今のモデルと合わなければ
        // モデル自身が捨てる。
        let model_state = std::mem::take(&mut state.model);
        let mut stores = Self::stores_from_snapshot(state, config.model.active_window.as_secs())?;

        // Purge maps whose paths are denied by the current admission policy.
        let denied_keys: Vec<_> = stores
            .maps
            .iter()
            .filter(|(_, map)| !services.admission.allow_map(&map.path))
            .map(|(_, map)| map.key())
            .collect();
        if !denied_keys.is_empty() {
            for key in &denied_keys {
                stores.remove_map_by_key(key);
            }
            info!(
                removed = denied_keys.len(),
                "purged maps denied by prefix policy"
            );
        }

        // 存在チェックによる prune。プレフィックスの purge が「設定で禁じたもの」を
        // 消すだけで、ディスク上の実在を一切見ないのは承知の上で、こちらは逆をやる。
        let pruned = Self::prune_missing(&mut stores);
        if !pruned.is_empty() {
            info!(
                example_maps = ?pruned.example_maps,
                "startup prune: removed {} maps (ENOENT/ENOTDIR); exes are kept on purpose",
                pruned.maps
            );
        }

        // exe の集合が確定してから復元する。モデルの行はパスで exe を指すので、
        // 引き当てられない行はここで落ちる。
        services.model.load_state(model_state, &stores);

        Ok(Self {
            status_tx: watch::Sender::new(StatusSnapshot::default()),
            accuracy: AccuracyTracker::new(AccuracyConfig::default()),
            residency: ResidencyCache::new(config.system.residency_ttl_cycles),
            config,
            services,
            stores,
            scan_id: 0,
            last_save: Instant::now(),
            started_at: Instant::now(),
            prefetch_all_failed: false,
            failures: RuntimeFailures::default(),
        })
    }

    /// `fs::metadata` が **ENOENT / ENOTDIR** を返したときだけ true。
    ///
    /// `Path::exists()` は EACCES・ESTALE・ETIMEDOUT でも false を返す。パーミッションが
    /// 無くて stat できないだけの実在パス（cifs の `/nas`、autofs、後から mount される
    /// 外付け）を記帳から落とすと、その起動で学習ごと失う。エラー kind を見て
    /// **本当に無いと分かったものだけ**消す。`tick` 内の ENOENT purge は
    /// `Path::exists()` を使っているが、あれは prefetch の計画に載った map だけの
    /// 話なので、ここで同じ実装を踏襲しない。
    fn gone_from_disk(path: &Path) -> bool {
        match std::fs::metadata(path) {
            Ok(_) => false,
            // ENOTDIR は経路の途中がディレクトリではなかった場合。やはり使えない。
            Err(err) => matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ),
        }
    }

    /// 起動時に、ディスクから消えた **map だけ**を記帳から外す。
    ///
    /// 実行中の掃除（`tick` の ENOENT purge）は **prefetch の計画に載った map だけ**が
    /// 対象で、計画はメモリ予算が律速でスコア上位が先に並ぶ。ステールなパスはスコア
    /// 最下位に固まるため計画に載らず、ENOENT を観測する機会そのものが無く、
    /// retention（既定 30 モデル日）も発動しない。実測で maps 74189 行のうち 9100 行
    /// （12.3%）が実体のないパスとして残り、4.5 時間で 544 件中 6 件しか減らなかった。
    /// 残った行は保存のたびに全 DELETE + 全 INSERT（`SqliteRepository::save_snapshot`）で
    /// 104 MB の DB を書き直させ続ける。
    ///
    /// **flatpak の名前空間パス（`/app/*` など）を消すことがこの修正の目的。**
    /// `/app/discord/Discord` は host 上に存在しないが flatpak 内プロセスの
    /// `/proc/<pid>/maps` に載る（procfs は `(deleted)` を除外するが名前空間パスは
    /// 除外しない）。デーモンは毎 tick 観測するのに stat は ENOENT、という
    /// 「永久 ENOENT クラス」で、実測 135 件（`~/.var/app/*` 109 件、flatpak runtime
    /// 30 件）が残っていた。map を消して学習の損得は無い。`exe_maps` は辺が張られた
    /// 事実だけで、重みも時刻も持たない。しかも `/app/*` は host 名前空間から
    /// `File::open` できない（`prefetch::executor::open_for_prefetch` は host 側で
    /// 開く）ので、候補に残っても prefetch は 1 バイトも読めない。
    ///
    /// ## exe は prune しない
    ///
    /// 以前は exe も消していたが、これは学習を捨ててゴースト辺を作るだけだった。
    ///
    /// - モデルの状態は exe を **パス 2 本**で指す（`MarkovModel::snapshot` の
    ///   `keys`）。exe を記帳から落とすと、その exe を指す辺は次回起動の
    ///   `MarkovModel::restore` で `unknown_exes` として行ごと捨てられる。
    /// - 消える exe の大半は flatpak 名前空間で、**次の tick でそのまま復活する**。
    ///   実測で flatpak 系 exe 7 件を毎起動で消し、6 件が最初の tick で再観測された。
    ///   削除 → 再学習の無駄な往復で、恒久寄与は 3 頂点ぶんしかなかった。
    /// - 活動集合 `Stores::active` は `stores_from_snapshot` が `last_seen_time` から
    ///   `load` の中で組み直すので、prune より先に作られる。prune で exe を落とすと
    ///   `active` に残った ExeId が引けなくなり、`MarkovModel::learn` は活動中の全ペアに
    ///   `ensure_edge` するので、実体のない exe を端に持つ辺が C(n, 2) で増える。
    ///   実測: 9 exe を削除した起動で status の model_entries = 117,370 = C(485,2)、
    ///   永続化は 113,050 = C(476,2)（`snapshot` が引けない辺を落とす）。差 4,320 本。
    ///
    /// exe を残せば `active ⊆ exes` が保たれ、ゴースト辺は生じない。exe を外す経路は
    /// `Stores::forget_stale`（活動集合の exe を明示的に避ける）だけになる。
    ///
    /// 参照ゼロになった map はここでは消さない — 毎 tick の `Stores::forget_stale` が
    /// 「参照が無い map は時刻に関係なく」外すので、そこが仕事場として正しい。
    ///
    /// 安全側への寄せ方として「prune 前に一度 save する」は採らなかった。save は
    /// 全 DELETE + 全 INSERT（実測 104 MB）を起動のたびに足すだけで**戻し先にならない**
    /// （次の autosave が同じファイルを上書く）。prune は `load` の中 = 最初の保存
    /// より前でしか起きないので、起動途中で死ねば DB は無傷のまま残る。代わりに
    /// **消したものをログに残す**: 件数と例を `info!`（既定の journald に出る）、
    /// 全件を `debug!`。誤 prune の疑い（起動時にまだ mount が上がっていない等）は
    /// journald を読めば追跡できる。
    fn prune_missing(stores: &mut Stores) -> StartupPrune {
        let dead_maps: Vec<_> = stores
            .maps
            .iter()
            .filter(|(_, map)| Self::gone_from_disk(&map.path))
            .map(|(_, map)| map.key())
            .collect();
        for key in &dead_maps {
            debug!(path = %key.path.display(), "startup prune: map is gone from disk");
            stores.remove_map_by_key(key);
        }

        StartupPrune {
            maps: dead_maps.len(),
            example_maps: dead_maps
                .iter()
                .take(5)
                .map(|key| key.path.clone())
                .collect(),
        }
    }

    /// Execute a single scan/update/predict/prefetch cycle without sleeping.
    pub async fn tick(&mut self) -> Result<TickReport, Error> {
        self.scan_id = self.scan_id.saturating_add(1);
        let now = self.stores.model_time;
        let tick_started = Instant::now();
        let mut timings = TickTimings::default();

        // `doscan` はここでは見ない。どの情報源を使うかは Scanner の組み立て時に
        // 決まっており、`doscan = false` は「procfs を情報源に入れない」を意味する。
        // ここで観測ごと飛ばすと、fanotify が動いていてもイベントが捨てられ、
        // 「procfs は使わず open 監視だけ」という構成が成立しなくなる。
        // 情報源が 1 つも無ければ観測は枠だけになり、以降の段は自然に何もしない。
        let stage = Instant::now();
        let observation = self.services.scanner.scan(now, self.scan_id)?;
        timings.scan = stage.elapsed();

        let memstat = observation.iter().find_map(|event| match event {
            ObservationEvent::MemStat { mem } => Some(*mem),
            _ => None,
        });

        // 実際に open されたファイルだけを精度計測に渡す。procfs 由来の MapSeen は
        // 「今マップされている」であって「今開かれた」ではないので、これを的中に
        // 数えると既に走っているプロセスのマップで precision が水増しされる。
        self.record_observed_opens(&observation);

        // 観測が枠だけなら更新も空になるので、ここでも `doscan` は見ない。
        let stage = Instant::now();
        let model_delta = self.services.updater.apply(
            &mut self.stores,
            &observation,
            self.services.admission.as_ref(),
        )?;
        timings.update = stage.elapsed();

        let model_ctx = ModelContext {
            stores: &self.stores,
            delta: &model_delta,
            scan_id: self.scan_id,
            cycle: self.config.model.cycle,
        };

        // 学習は `dopredict` で止めない。prefetch を切っている間もモデルを冷やすと、
        // 再開したときのモデルが観測の空白を挟んだものになる。
        let stage = Instant::now();
        self.services.model.learn(model_ctx);
        timings.learn = stage.elapsed();

        // 予算が 0 なら、スコアがどうであれ計画は空になる。そこで推論を回すと、
        // 全 map のスコアを出して捨てるだけになる（600 万 map で 1 tick 1.5 s）。
        // しかも予算が 0 になるのはメモリが逼迫したときで、大きな表を作るのが
        // いちばん迷惑な瞬間でもある。学習は上で済んでいるので、モデルは何も
        // 失わない。memstat が取れなかった tick も計画は空なので同じく省く。
        let room = self.config.system.dopredict
            && memstat.is_some_and(|mem| self.services.planner.budget_bytes(&mem) > 0);

        let stage = Instant::now();
        let prediction = if room {
            self.services.model.predict(model_ctx)
        } else {
            Prediction::default()
        };
        timings.predict = stage.elapsed();

        // 追い出しはメモリ逼迫でしか起きない。利用可能量が目に見えて減っていたら
        // 常駐の記憶を捨て、温め直しの機会を逃さないようにする。
        if let Some(mem) = memstat
            && self
                .residency
                .observe_available(mem.available.saturating_mul(1024))
        {
            debug!("available memory fell; dropped cached residency hints");
        }

        let stage = Instant::now();
        let plan = match memstat {
            Some(mem) if room => self.services.planner.plan(
                &prediction,
                &self.stores,
                &mem,
                &self.residency,
                self.scan_id,
            ),
            _ => PrefetchPlan::empty(),
        };
        timings.plan = stage.elapsed();

        let stage = Instant::now();
        let prefetch = self.services.prefetcher.execute(&plan, &self.stores).await;
        timings.prefetch = stage.elapsed();

        // 計画が丸ごと失敗するのは設定や権限の問題で、1 件ずつの `debug!` では
        // 気づけない。`O_NOATIME` が非 root で全ファイルを弾いていたとき、
        // 計画は毎 tick 立つのに 1 バイトも温まらず、その事実がどこにも
        // 出ていなかった。状態が変わったときだけ言う（毎 tick は雑音）。
        let all_failed = !plan.maps.is_empty() && prefetch.failures.len() == plan.maps.len();
        if all_failed != self.prefetch_all_failed {
            self.prefetch_all_failed = all_failed;
            if all_failed {
                warn!(
                    planned = plan.maps.len(),
                    example = ?prefetch.failures.first().map(|k| k.path.clone()),
                    "every planned map failed to prefetch; nothing is being warmed"
                );
            } else {
                info!("prefetch recovered; maps are being warmed again");
            }
        }

        // 精度の記録は prefetch の後。失敗したパスを除くには結果が要る。温められ
        // なかったファイルを分母に残すと、権限のないファイルが計画に居座るだけで
        // precision が下がり続け、予測の質と読み取りの失敗が混ざる。
        self.residency
            .record_resident(self.scan_id, prefetch.fully_resident.iter().copied());
        self.residency.prune(self.scan_id);

        let failed: rustc_hash::FxHashSet<std::sync::Arc<std::path::Path>> = prefetch
            .failures
            .iter()
            .map(|key| key.path.clone())
            .collect();
        self.accuracy.record_prefetch(
            self.scan_id,
            planned_records(&plan, &self.stores, &prefetch),
            // 常駐と分かって計画から外したものも渡す。温めなかったが、開かれた
            // ときキャッシュに載っていたのは確かなので、取りこぼしではない。
            resident_paths(&plan, &self.stores),
            &failed,
            self.services.prefetcher.performs_io(),
        );

        // Remove maps whose files no longer exist on disk.
        if !prefetch.failures.is_empty() {
            let mut removed = 0usize;
            for key in &prefetch.failures {
                if !key.path.exists() {
                    self.stores.remove_map_by_key(key);
                    removed += 1;
                }
            }
            if removed > 0 {
                debug!(removed, "purged stale maps for missing files");
            }
        }

        // Advance model time by one cycle.
        self.stores.model_time = self
            .stores
            .model_time
            .saturating_add(self.config.model.cycle.as_secs());

        timings.total = tick_started.elapsed();
        self.publish_status(
            &prediction,
            &plan,
            &prefetch,
            memstat,
            timings,
            &model_delta,
        );

        Ok(TickReport {
            scan_id: self.scan_id,
            model_delta,
            prediction: prediction.summarize(),
            prefetch,
            memstat,
        })
    }

    /// 観測イベントから「実際に open されたファイル」を取り出し、精度計測へ渡す。
    fn record_observed_opens(&mut self, observation: &[ObservationEvent]) {
        let mut opens = Vec::new();
        let mut saw_file_open = false;

        for event in observation {
            let ObservationEvent::MapSeen { map, origin, .. } = event else {
                continue;
            };
            if *origin != crate::observation::ObservationOrigin::FileOpen {
                continue;
            }
            saw_file_open = true;
            // 適格性の判定は AdmissionPolicy に委ねる。recall の分母から
            // そもそも prefetch 対象外のパスを除くのが目的（ADR-0001 のとおり、
            // フィルタの権威はここではなく AdmissionPolicy にある）。
            let eligible = self.services.admission.allow_map(&map.path);
            opens.push(crate::metrics::ObservedOpen {
                path: map.path.clone(),
                eligible,
                executable: map.executable,
            });
        }

        // fanotify が動いていれば、通常はどこかの tick で必ず何らかの open を拾う。
        // 一度でも拾えたら計測可能とみなす。拾えない環境（CAP_SYS_ADMIN なし）では
        // available が false のままになり、消費側は「精度 0%」ではなく
        // 「測定不能」と表示できる。
        if saw_file_open {
            self.accuracy.set_available(true);
        }

        self.accuracy.record_opens(opens);
    }

    fn publish_status(
        &self,
        prediction: &Prediction,
        plan: &PrefetchPlan,
        report: &PrefetchReport,
        memstat: Option<crate::domain::MemStat>,
        timings: TickTimings,
        model_delta: &ModelDelta,
    ) {
        let started = Instant::now();
        let mut snapshot = build_snapshot(SnapshotInput {
            scan_id: self.scan_id,
            uptime: self.started_at.elapsed(),
            cycle: self.config.model.cycle,
            backend: self.services.prefetcher.name(),
            stores: &self.stores,
            prediction,
            plan,
            report,
            memstat,
            timings,
            accuracy: self.accuracy.view(),
            admission: self.services.admission.stats(),
            sources: self.services.scanner.source_stats(),
            predictor: self.services.model.status(),
            model_entries: self.services.model.size(),
            new_exes: model_delta.new_exes.len(),
            new_maps: model_delta.new_maps.len(),
            gone_exes: model_delta.forgotten.exes,
            gone_maps: model_delta.forgotten.maps,
            unlearned_opens: model_delta.unlearned_opens,
            top_n: DEFAULT_TOP_N,
        });
        // 組み立て自身の時間も載せる。計測の外に置くと、ここが重くなっても
        // どこにも出ない（実際に 1 周期 17 秒かかっていて見えなかった）。
        let status = started.elapsed();
        snapshot.timings.status = status;
        snapshot.timings.total += status;

        // 購読者がいなくてもエラーにはしない。TUI を使わない運転が通常。
        let _ = self.status_tx.send(snapshot);
    }

    /// 最新の [`StatusSnapshot`] を購読する。
    ///
    /// TUI と status ソケットの両方がこれを使う。どちらも「最新の状態」だけを
    /// 必要とするので、途中の値を取りこぼしても支障はない。
    pub fn status_rx(&self) -> watch::Receiver<StatusSnapshot> {
        self.status_tx.subscribe()
    }

    /// Run ticks until the cancellation token is triggered. Handles autosave.
    ///
    /// # 一時的な失敗でデーモンを終わらせない
    ///
    /// tick の中身は観測・記帳・学習・予測・温めと、外部に触る段が多い。1 段でも
    /// `?` で抜けてプロセスごと落ちていたのでは、温められているはずのものが
    /// 次回起動まで冷えたままになる。だからここでは失敗を **数えて** 継続する。
    ///
    /// 致命的なもの（設定不正・DB を開けない・プレフィックス指定の矛盾）は
    /// 起動時にだけ分かる類のもので、`PreloadEngine::load` と `cli` の起動経路が
    /// 既にエラーにして落ちる。このループまで来た失敗は、次のサイクルでは直って
    /// いる一時的なものと扱う。それが成り立たない場合（DB が恒久的に書けない等）は
    /// 保存だけが効かない状態で動き続けるが、prefetch は動くのでデーモンを
    /// 止めるより損害が小さい。
    ///
    /// 失敗しても「サイクルは消費した」ことにする。`did_tick` を立てないと次 tick
    /// までの sleep が飛んで、直らない失敗が CPU を 1 コア飽和させる熱ループに
    /// なる（`model.cycle = 0` のとき実際に起きた形と同じ）。
    pub async fn run_until(
        &mut self,
        cancel: CancellationToken,
        mut control_rx: mpsc::UnboundedReceiver<ControlEvent>,
    ) -> Result<(), Error> {
        // 終了理由。`'daemon` を抜けた場所が「キャンセルされた場所」であることを
        // 値で伝える（`shutdown` フラグだと初期値を読まない、と怒られる形になる）。
        let shutdown = 'daemon: loop {
            let tick_start = self.services.clock.now();
            let mut did_tick = false;
            tokio::select! {
                _ = cancel.cancelled() => {
                    break 'daemon true;
                }
                Some(event) = control_rx.recv() => {
                    self.handle_control_event(event).await;
                }
                result = self.tick() => {
                    match result {
                        Ok(_) => self.failures.consecutive_ticks = 0,
                        Err(err) => {
                            self.failures.ticks += 1;
                            self.failures.consecutive_ticks += 1;
                            Self::log_failure("tick", self.failures.consecutive_ticks, &err);
                        }
                    }
                    // 成功でも失敗でも、この反復は 1 サイクルを消費した。
                    did_tick = true;
                }
            }

            let autosave = self
                .config
                .persistence
                .autosave_interval
                .unwrap_or(self.config.system.autosave);

            if autosave.as_secs() > 0 {
                let elapsed = self.last_save.elapsed();
                if elapsed >= autosave && self.try_save("autosave").await {
                    // 失敗時に `last_save` を進めない = 次サイクルでやり直す。
                    // 進めると、直らない間に保存が黙って止まる。
                    self.last_save = Instant::now();
                }
            }

            if !did_tick {
                continue;
            }

            // 次 tick までのあいだも制御要求を受け付ける。
            //
            // ここは以前 `sleep` だけを見ていた。だから再読込（SIGHUP）も状態保存
            // （SIGUSR2）も、次の tick が始まるまで最大 1 cycle（既定 20 秒）届かない。
            // `systemctl reload preload-ng` を叩いても当分何も起きない、という見え方
            // になる。寝ている時間を「残り時間」に分解して、その都度選び直す。
            loop {
                let elapsed = tick_start.elapsed();
                if elapsed >= self.config.model.cycle {
                    break;
                }
                let remaining = self.config.model.cycle - elapsed;
                tokio::select! {
                    _ = cancel.cancelled() => {
                        break 'daemon true;
                    }
                    Some(event) = control_rx.recv() => {
                        self.handle_control_event(event).await;
                    }
                    _ = self.services.clock.sleep(remaining) => {}
                }
            }
        };

        if shutdown {
            info!("shutdown requested");
            if self.config.persistence.save_on_shutdown {
                self.try_save("shutdown").await;
            }
        }
        Ok(())
    }

    /// 制御要求を 1 件処理する。
    ///
    /// 失敗は数えてログに出すだけで、ループを終わらせない。要求が効かなかった
    /// だけでデーモンが死ぬのは、いちばん痛い形になる。
    async fn handle_control_event(&mut self, event: ControlEvent) {
        if let Err(err) = self.handle_control(event).await {
            self.failures.controls += 1;
            Self::log_failure("control request", self.failures.controls, &err);
        }
    }

    /// Persist current state via the configured repository.
    ///
    /// `&mut self` を取るのは、共有参照だと await をまたいだ借用のせいで
    /// `PreloadEngine: Sync` が要求されるため。エンジンは排他所有なので
    /// `&mut` に費用は無く、`Sync` を要求すると、パイプの受信端を持つ
    /// プロセス外の予測器が入らなくなる（`Receiver` は `Sync` でない）。
    pub async fn save(&mut self) -> Result<(), Error> {
        let snapshot = Self::build_snapshot(&self.stores, self.services.model.as_ref());
        self.services.repo.save(&snapshot).await
    }

    /// 保存して、失敗を数えてログに出す。[`run_until`](Self::run_until) は
    /// 保存の失敗で終わらないので、成否だけを返す。
    async fn try_save(&mut self, reason: &str) -> bool {
        match self.save().await {
            Ok(()) => true,
            Err(err) => {
                self.failures.saves += 1;
                Self::log_failure(reason, self.failures.saves, &err);
                false
            }
        }
    }

    /// 一時的な失敗をログに出す。
    ///
    /// 1 回目と 100 回ごとに `error!`、そのあいだは `debug!`。毎サイクル `error!` を
    /// 出すと、同じ原因の繰り返しでログが埋まって他のエラーが見えなくなる。
    fn log_failure(what: &str, count: u64, err: &Error) {
        if count == 1 || count.is_multiple_of(100) {
            error!(
                what,
                failures = count,
                %err,
                "transient failure; the daemon keeps running and counts it"
            );
        } else {
            debug!(what, failures = count, %err, "transient failure");
        }
    }

    /// 一時的な失敗の累計。`dump-status` とテストから見る。
    pub fn failures(&self) -> RuntimeFailures {
        self.failures
    }

    /// Read-only access to in-memory stores (useful for tests).
    pub fn stores(&self) -> &Stores {
        &self.stores
    }

    async fn handle_control(&mut self, event: ControlEvent) -> Result<(), Error> {
        match event {
            ControlEvent::Reload(bundle) => {
                self.apply_reload(*bundle);
                info!("config reloaded");
            }
            ControlEvent::DumpStatus => {
                self.dump_status();
            }
            ControlEvent::SaveNow => {
                // 失敗を `run_until` まで返す。ここでは落とさないが、失敗した
                // 事実を呼び出し側（数えてログに出す）に渡す。
                self.save().await?;
                self.last_save = Instant::now();
                info!("state saved");
            }
        }
        Ok(())
    }

    /// 再読み込みで入ってきたサービス群を差し替える。
    ///
    /// 設定・受け入れ・学習・計画・prefetch は状態を持たないのでそのまま差し替える。
    /// モデルだけ別扱いで、**覚えていたものを移してから**差し替える。下記参照。
    fn apply_reload(&mut self, mut bundle: ReloadBundle) {
        if bundle.config.persistence.state_path != self.config.persistence.state_path {
            warn!(
                current = ?self.config.persistence.state_path,
                requested = ?bundle.config.persistence.state_path,
                "ignoring state_path change during reload"
            );
            bundle.config.persistence.state_path = self.config.persistence.state_path.clone();
        }

        if bundle.config.system.residency_ttl_cycles != self.config.system.residency_ttl_cycles {
            // 期限が変わったら記憶を作り直す。古い期限で入れた項目を新しい期限で
            // 判定すると、意図より長く（または短く）信じることになる。
            self.residency = ResidencyCache::new(bundle.config.system.residency_ttl_cycles);
        }

        // 学習状態を新しいモデルへ引き継ぐ。
        //
        // `build_reload_bundle` が組み立てるモデルは常に**空**である。だからここで
        // 素直に差し替えると、そのあとの最初の保存で `model_state` が 0 行になる。
        // 観測の記帳は `self.stores` が持っているため `exes` / `maps` / `exe_maps` は
        // 無傷で、学習した辺だけが静かに消える。起動時 (`PreloadEngine::load`) がやる
        // `load_state` をリロードがやっていない、という非対称が原因だった。
        // SIGHUP 1 回が学習を全部捨てる。
        //
        // 順序が肝心で、読み込みは**差し替え前**にやる。`load_state` は成否を返さないので、
        // 差し替えたあとでは失敗を判定しても旧モデルへ戻せない。旧モデルを戻せるうちに
        // 確かめる。
        let learned = self.services.model.save_state(&self.stores);
        let handed = learned.rows.len();
        let previous_name = self.services.model.name().to_string();
        bundle.model.load_state(learned, &self.stores);

        // 同じ `Stores` を渡して書き戻させ、受け取った行数を比べる。渡したものが
        // 返ってこないなら、このモデルは状態を復元できない。
        //
        // 名前が違う場合は意図的なモデルの乗り換えで、行数が減るのは期待側である。
        // 新しいモデルは自分の退避先として同じ行を受け取っているので、旧モデルを
        // 引き継ぐのは「同じモデルなのに復元できなかった」場合だけに絞る。
        let restored = bundle.model.save_state(&self.stores).rows.len();
        let keep_previous = handed > 0 && bundle.model.name() == previous_name && restored < handed;
        if keep_previous {
            error!(
                model = %previous_name,
                handed,
                restored,
                "reload did not restore the model state; keeping the previous model"
            );
        }

        self.config = bundle.config;
        self.services.admission = bundle.admission;
        self.services.updater = bundle.updater;
        if !keep_previous {
            self.services.model = bundle.model;
        }
        self.services.planner = bundle.planner;
        self.services.prefetcher = bundle.prefetcher;
    }

    fn dump_status(&self) {
        let exe_count = self.stores.exes.iter().count();
        let map_count = self.stores.maps.iter().count();
        let model_entries = self.services.model.size();
        let active_count = self.stores.active.exes().len();

        info!(?self.config, "current config");
        info!(
            exe_count,
            map_count,
            model = self.services.model.name(),
            ?model_entries,
            active_count,
            model_time = self.stores.model_time,
            failures = ?self.failures,
            "state summary"
        );
        if let Some(stats) = self.services.admission.stats() {
            info!(?stats, "admission policy stats");
        }

        // 温め損ねているものを名前で出す。recall の数字だけでは、追う価値の
        // ある取りこぼしなのか、ログや一時ファイルのように prefetch の対象に
        // なりようがないものなのかが分からない。
        let accuracy = self.accuracy.view();
        if accuracy.available && !accuracy.top_uncovered.is_empty() {
            for (path, count) in &accuracy.top_uncovered {
                info!(opens = count, path = %path.display(), "not warmed when opened");
            }
        }
    }

    /// 保存する形を組み立てる。
    ///
    /// 観測の記帳（`stores`）とモデルの状態（`model`）を別々に集める。モデル側の
    /// 形はモデルが決めるので、ここは中身を知らない。
    fn build_snapshot(stores: &Stores, model: &dyn PredictionModel) -> StoresSnapshot {
        let mut exes = Vec::new();
        for (_, exe) in stores.exes.iter() {
            exes.push(ExeRecord {
                path: exe.key.path().to_path_buf(),
                total_running_time: exe.total_running_time,
                last_seen_time: exe.last_seen_time,
            });
        }

        let mut maps = Vec::new();
        for (_, map) in stores.maps.iter() {
            maps.push(MapRecord {
                path: map.path.to_path_buf(),
                offset: map.offset,
                length: map.length,
                update_time: map.update_time,
            });
        }

        let mut exe_maps = Vec::new();
        for (exe_id, exe) in stores.exes.iter() {
            for map_id in stores.exe_maps.maps_for_exe(exe_id) {
                if let Some(map) = stores.maps.get(map_id) {
                    exe_maps.push(ExeMapRecord {
                        exe_path: exe.key.path().to_path_buf(),
                        map_key: map.key(),
                    });
                }
            }
        }

        StoresSnapshot {
            meta: SnapshotMeta {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                app_version: None,
                created_at: Some(SystemTime::now()),
            },
            state: StateSnapshot {
                model_time: stores.model_time,
                last_accounting_time: stores.last_accounting_time,
                exes,
                maps,
                exe_maps,
                model: model.save_state(stores),
            },
        }
    }

    /// 観測の記帳だけを組み立て直す。モデルの状態は
    /// [`PredictionModel::load_state`] が別に受け取る。
    fn stores_from_snapshot(state: StateSnapshot, active_window: u64) -> Result<Stores, Error> {
        let mut stores = Stores {
            model_time: state.model_time,
            last_accounting_time: state.last_accounting_time,
            ..Default::default()
        };

        for map in state.maps {
            let segment = MapSegment::new(map.path, map.offset, map.length, map.update_time);
            stores.ensure_map(segment);
        }

        for exe in state.exes {
            let exe_key = ExeKey::new(exe.path);
            let exe_id = stores.ensure_exe(exe_key);
            if let Some(exe_mut) = stores.exes.get_mut(exe_id) {
                exe_mut.total_running_time = exe.total_running_time;
                exe_mut.last_seen_time = exe.last_seen_time;
            }
        }

        // Rebuild active set based on last_seen_time and window.
        for (exe_id, exe) in stores.exes.iter() {
            if let Some(last_seen) = exe.last_seen_time
                && stores.model_time.saturating_sub(last_seen) <= active_window
            {
                stores.active.update([exe_id], stores.model_time);
            }
        }

        for record in state.exe_maps {
            let exe_key = ExeKey::new(record.exe_path);
            let map_key = record.map_key;
            let exe_id = stores
                .exes
                .id_by_key(&exe_key)
                .ok_or_else(|| Error::ExeMissing(exe_key.path().to_path_buf()))?;
            let map_id = stores
                .maps
                .id_by_key(&map_key)
                .ok_or_else(|| Error::MapMissing(map_key.path.to_path_buf()))?;
            stores.attach_map(exe_id, map_id);
        }

        Ok(stores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeKey, MapKey, MapSegment, MemStat};
    use crate::observation::{AdmissionDecision, AdmissionPolicy, CandidateExe, Completeness};
    use crate::observation::{ModelUpdater, Observation, ObservationEvent, Scanner};
    use crate::persistence::{NoopRepository, SqliteRepository};
    use crate::prediction::{MarkovModel, ModelRow, ModelState, Prediction};
    use crate::prefetch::{
        PrefetchPlan, PrefetchPlanner, PrefetchReport, Prefetcher, ResidencyCache,
    };
    use async_trait::async_trait;
    use proptest::prelude::*;
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[derive(Debug, Clone)]
    struct Recording {
        id: u32,
        hits: Arc<AtomicU32>,
    }

    impl Recording {
        fn record(&self) {
            self.hits.store(self.id, Ordering::SeqCst);
        }
    }

    #[derive(Debug, Default)]
    struct StaticScanner;

    impl Scanner for StaticScanner {
        fn scan(&mut self, time: u64, scan_id: u64) -> Result<Observation, Error> {
            Ok(vec![
                ObservationEvent::ObsBegin { time, scan_id },
                ObservationEvent::MemStat {
                    mem: MemStat {
                        total: 1,
                        available: 1,
                        free: 1,
                        cached: 1,
                        pagein: 0,
                        pageout: 0,
                    },
                },
                ObservationEvent::ObsEnd {
                    time,
                    scan_id,
                    warnings: Vec::new(),
                },
            ])
        }
    }

    impl AdmissionPolicy for Recording {
        fn allow_exe(&self, _path: &Path) -> bool {
            self.record();
            true
        }

        fn allow_map(&self, _path: &Path) -> bool {
            self.record();
            true
        }

        fn decide(&self, _candidate: &CandidateExe) -> AdmissionDecision {
            self.record();
            AdmissionDecision::Accept {
                completeness: Completeness::Full,
            }
        }
    }

    impl ModelUpdater for Recording {
        fn apply(
            &mut self,
            _stores: &mut Stores,
            _observation: &Observation,
            policy: &dyn AdmissionPolicy,
        ) -> Result<ModelDelta, Error> {
            self.record();
            let candidate = CandidateExe::new(Arc::from(Path::new("/bin/test")), 0);
            let _ = policy.decide(&candidate);
            Ok(ModelDelta::default())
        }
    }

    impl PredictionModel for Recording {
        fn learn(&mut self, _ctx: ModelContext<'_>) {
            self.record();
        }

        fn predict(&mut self, _ctx: ModelContext<'_>) -> Prediction {
            self.record();
            Prediction::default()
        }

        fn name(&self) -> &str {
            "recording"
        }

        fn size(&self) -> Option<usize> {
            None
        }
    }

    impl PrefetchPlanner for Recording {
        fn plan(
            &self,
            _prediction: &Prediction,
            _stores: &Stores,
            _memstat: &MemStat,
            _resident: &ResidencyCache,
            _now: u64,
        ) -> PrefetchPlan {
            self.record();
            PrefetchPlan {
                maps: Vec::new(),
                total_bytes: 0,
                budget_bytes: 0,
                skipped_resident: Vec::new(),
            }
        }

        fn budget_bytes(&self, _memstat: &MemStat) -> u64 {
            1
        }
    }

    #[async_trait]
    impl Prefetcher for Recording {
        async fn execute(&self, _plan: &PrefetchPlan, _stores: &Stores) -> PrefetchReport {
            self.record();
            PrefetchReport::default()
        }

        fn name(&self) -> &'static str {
            "recording"
        }
    }

    proptest! {
        /// 保存と復元が、観測の記帳（exe / map / exe-map）とモデルの状態の
        /// どちらも保つこと。
        ///
        /// モデルの値は f16 に丸められるので、生成した値そのものとではなく
        /// **1 度読み込んだ後の値**と比べる。丸めは 1 回だけ起きるべきで、
        /// 往復のたびに劣化するなら失敗する。
        #[test]
        fn snapshot_roundtrip_preserves_stores_and_model(
            exe_count in 0usize..8,
            map_count in 0usize..8,
            attachments in prop::collection::vec((0u8..16, 0u8..16), 0..30),
            edges in prop::collection::vec(edge_strategy(), 0..20),
            model_time in 0u64..1_000,
        ) {
            let mut stores = Stores {
                model_time,
                last_accounting_time: model_time,
                ..Default::default()
            };

            let exe_ids: Vec<_> = (0..exe_count)
                .map(|i| {
                    let id = stores.ensure_exe(ExeKey::new(format!("/exe/{i}")));
                    if let Some(exe) = stores.exes.get_mut(id) {
                        exe.last_seen_time = Some(model_time);
                        exe.total_running_time = (i as u64) * 10;
                        exe.running = i % 2 == 0;
                    }
                    // モデルの辺は活動中の exe にしか残らない。復元側は
                    // `last_seen_time` から活動集合を組み直すので、こちらも
                    // 同じ状態にしておく。
                    stores.active.update([id], model_time);
                    id
                })
                .collect();

            let map_ids: Vec<_> = (0..map_count)
                .map(|i| {
                    stores.ensure_map(MapSegment::new(
                        format!("/map/{i}"),
                        (i as u64) * 4096,
                        1024,
                        model_time,
                    ))
                })
                .collect();

            if !exe_ids.is_empty() && !map_ids.is_empty() {
                for (e, m) in attachments {
                    let exe = exe_ids[e as usize % exe_ids.len()];
                    let map = map_ids[m as usize % map_ids.len()];
                    stores.attach_map(exe, map);
                }
            }

            let config = Config::default();

            // 空のモデルに名乗らせて、名前と版を借りる。テストから定数を
            // 触らないので、モデル側で版を上げてもここは壊れない。
            let mut seed = MarkovModel::new(&config).save_state(&stores);
            if exe_count >= 2 {
                let mut seen = HashSet::new();
                for (a_idx, b_idx, ttl, tp, both_time) in edges {
                    let a = a_idx as usize % exe_count;
                    let b = b_idx as usize % exe_count;
                    if a == b || !seen.insert((a.min(b), a.max(b))) {
                        continue;
                    }
                    let mut values: Vec<f64> = ttl.iter().map(|v| *v as f64).collect();
                    for row in tp {
                        values.extend(row.iter().map(|v| *v as f64));
                    }
                    values.push(both_time as f64);
                    seed.rows.push(ModelRow {
                        keys: vec![
                            std::path::PathBuf::from(format!("/exe/{}", a.min(b))),
                            std::path::PathBuf::from(format!("/exe/{}", a.max(b))),
                        ],
                        values,
                    });
                }
            }

            let mut model = MarkovModel::new(&config);
            model.load_state(seed, &stores);
            let expected_rows = rows_by_key(&model.save_state(&stores));

            let snapshot = PreloadEngine::build_snapshot(&stores, &model);
            let restored = PreloadEngine::stores_from_snapshot(snapshot.state.clone(), 1_000_000)
                .expect("rehydrate failed");
            let mut restored_model = MarkovModel::new(&config);
            restored_model.load_state(snapshot.state.model.clone(), &restored);

            let exe_set: HashSet<_> = snapshot
                .state
                .exes
                .iter()
                .map(|exe| exe.path.clone())
                .collect();
            let map_set: HashSet<_> = snapshot
                .state
                .maps
                .iter()
                .map(|map| MapKey::new(map.path.clone(), map.offset, map.length))
                .collect();
            let exe_map_set: HashSet<_> = snapshot
                .state
                .exe_maps
                .iter()
                .map(|record| (record.exe_path.clone(), record.map_key.clone()))
                .collect();

            let restored_exes: HashSet<_> = restored
                .exes
                .iter()
                .map(|(_, exe)| exe.key.path().to_path_buf())
                .collect();
            let restored_maps: HashSet<_> = restored
                .maps
                .iter()
                .map(|(_, map)| map.key())
                .collect();

            prop_assert_eq!(restored_exes, exe_set);
            prop_assert_eq!(restored_maps, map_set);

            let restored_exe_maps: HashSet<_> = restored
                .exes
                .iter()
                .flat_map(|(exe_id, exe)| {
                    restored
                        .exe_maps
                        .maps_for_exe(exe_id)
                        .filter_map(|map_id| restored.maps.get(map_id))
                        .map(move |map| (exe.key.path().to_path_buf(), map.key()))
                })
                .collect();

            prop_assert_eq!(restored_exe_maps, exe_map_set);

            let restored_rows = rows_by_key(&restored_model.save_state(&restored));
            prop_assert_eq!(
                restored_rows.keys().cloned().collect::<HashSet<_>>(),
                expected_rows.keys().cloned().collect::<HashSet<_>>()
            );
            for (key, values) in expected_rows {
                prop_assert_eq!(restored_rows.get(&key), Some(&values), "row {:?}", key);
            }
        }
    }

    /// モデルの行をキーで引ける形にする。行の並びは保存の順に依存するので、
    /// 比べるときは並びを外す。
    fn rows_by_key(state: &ModelState) -> HashMap<Vec<std::path::PathBuf>, Vec<f64>> {
        state
            .rows
            .iter()
            .map(|row| (row.keys.clone(), row.values.clone()))
            .collect()
    }

    /// 学習と推論を別々に数えるモデル。
    #[derive(Debug, Clone, Default)]
    struct Counting {
        learned: Arc<AtomicU32>,
        predicted: Arc<AtomicU32>,
    }

    impl PredictionModel for Counting {
        fn learn(&mut self, _ctx: ModelContext<'_>) {
            self.learned.fetch_add(1, Ordering::SeqCst);
        }

        fn predict(&mut self, _ctx: ModelContext<'_>) -> Prediction {
            self.predicted.fetch_add(1, Ordering::SeqCst);
            Prediction::default()
        }

        fn name(&self) -> &str {
            "counting"
        }

        fn size(&self) -> Option<usize> {
            None
        }
    }

    /// 予算が常に 0 の planner。計画を頼まれたら数える。
    #[derive(Debug, Clone, Default)]
    struct NoRoom {
        planned: Arc<AtomicU32>,
    }

    impl PrefetchPlanner for NoRoom {
        fn plan(
            &self,
            _prediction: &Prediction,
            _stores: &Stores,
            _memstat: &MemStat,
            _resident: &ResidencyCache,
            _now: u64,
        ) -> PrefetchPlan {
            self.planned.fetch_add(1, Ordering::SeqCst);
            PrefetchPlan::empty()
        }

        fn budget_bytes(&self, _memstat: &MemStat) -> u64 {
            0
        }
    }

    /// 予算が 0 なら推論も計画も回さない。学習は回す。
    #[tokio::test]
    async fn no_budget_skips_prediction_but_keeps_learning() {
        let mut config = Config::default();
        config.system.dopredict = true;
        config.model.cycle = Duration::from_secs(1);

        let model = Counting::default();
        let planner = NoRoom::default();
        let hits = Arc::new(AtomicU32::new(0));
        let services = Services {
            scanner: Box::new(StaticScanner),
            admission: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            model: Box::new(model.clone()),
            planner: Box::new(planner.clone()),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            repo: Box::new(NoopRepository),
            clock: Box::new(crate::clock::SystemClock),
        };

        let mut engine = PreloadEngine::new(config, services).await.expect("engine");
        engine.tick().await.expect("tick");
        engine.tick().await.expect("tick");

        assert_eq!(model.learned.load(Ordering::SeqCst), 2, "学習は毎 tick");
        assert_eq!(model.predicted.load(Ordering::SeqCst), 0);
        assert_eq!(planner.planned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reload_swaps_runtime_services() {
        let mut config = Config::default();
        config.system.doscan = true;
        config.system.dopredict = true;
        config.model.cycle = Duration::from_secs(1);

        let admission_hits = Arc::new(AtomicU32::new(0));
        let updater_hits = Arc::new(AtomicU32::new(0));
        let predictor_hits = Arc::new(AtomicU32::new(0));
        let planner_hits = Arc::new(AtomicU32::new(0));
        let prefetcher_hits = Arc::new(AtomicU32::new(0));

        let services = Services {
            scanner: Box::new(StaticScanner),
            admission: Box::new(Recording {
                id: 1,
                hits: admission_hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: updater_hits.clone(),
            }),
            model: Box::new(Recording {
                id: 1,
                hits: predictor_hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 1,
                hits: planner_hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: prefetcher_hits.clone(),
            }),
            repo: Box::new(NoopRepository),
            clock: Box::new(crate::clock::SystemClock),
        };

        let mut engine = PreloadEngine::new(config.clone(), services)
            .await
            .expect("engine");
        engine.tick().await.expect("tick");

        assert_eq!(admission_hits.load(Ordering::SeqCst), 1);
        assert_eq!(updater_hits.load(Ordering::SeqCst), 1);
        assert_eq!(predictor_hits.load(Ordering::SeqCst), 1);
        assert_eq!(planner_hits.load(Ordering::SeqCst), 1);
        assert_eq!(prefetcher_hits.load(Ordering::SeqCst), 1);

        let bundle = ReloadBundle {
            config: config.clone(),
            admission: Box::new(Recording {
                id: 2,
                hits: admission_hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 2,
                hits: updater_hits.clone(),
            }),
            model: Box::new(Recording {
                id: 2,
                hits: predictor_hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 2,
                hits: planner_hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 2,
                hits: prefetcher_hits.clone(),
            }),
        };

        engine.apply_reload(bundle);
        engine.tick().await.expect("tick");

        assert_eq!(admission_hits.load(Ordering::SeqCst), 2);
        assert_eq!(updater_hits.load(Ordering::SeqCst), 2);
        assert_eq!(predictor_hits.load(Ordering::SeqCst), 2);
        assert_eq!(planner_hits.load(Ordering::SeqCst), 2);
        assert_eq!(prefetcher_hits.load(Ordering::SeqCst), 2);
    }

    fn edge_strategy() -> impl Strategy<Value = (u8, u8, [f32; 4], [[f32; 4]; 4], u64)> {
        (
            0u8..16,
            0u8..16,
            prop::array::uniform4(0f32..100f32),
            prop::array::uniform4(prop::array::uniform4(0f32..1f32)),
            0u64..10_000,
        )
    }

    /// 指定ディレクトリ配下の map を拒否する受け入れ方針。
    ///
    /// 以前は「`/tmp/` 配下を拒否」だった。起動時の prune（`PreloadEngine::prune_missing`）
    /// が実在しないパスを記帳から外すので、テストの exe / map は実在させないといけない。
    /// tempdir は `/tmp` の下なので、`/tmp` 拒否のままだと「policy で消えた」のか
    /// 「prune で消えた」のか区別できない。
    #[derive(Debug)]
    struct DenyUnder {
        denied: std::path::PathBuf,
    }

    impl AdmissionPolicy for DenyUnder {
        fn allow_exe(&self, _path: &Path) -> bool {
            true
        }
        fn allow_map(&self, path: &Path) -> bool {
            !path.starts_with(&self.denied)
        }
        fn decide(&self, _candidate: &CandidateExe) -> AdmissionDecision {
            AdmissionDecision::Accept {
                completeness: Completeness::Full,
            }
        }
    }

    /// A repository that returns a fixed snapshot.
    struct FixedRepo(StoresSnapshot);

    #[async_trait]
    impl StateRepository for FixedRepo {
        async fn load(&self) -> Result<StoresSnapshot, Error> {
            Ok(self.0.clone())
        }
        async fn save(&self, _snapshot: &StoresSnapshot) -> Result<(), Error> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn load_purges_maps_denied_by_policy() {
        use crate::domain::MapKey;
        use crate::persistence::{
            ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta,
            StateSnapshot, StoresSnapshot,
        };

        // 起動時の prune は実在するパスだけを残すので、このテストの exe / map も
        // 実在させる。実在しないパスは prune の対象で、policy のせいではない。
        let dir = tempfile::tempdir().expect("tempdir");
        let denied_dir = dir.path().join("denied");
        std::fs::create_dir_all(&denied_dir).expect("denied dir");
        let exe_path = dir.path().join("app");
        let allowed_path = dir.path().join("lib.so");
        let denied_path = denied_dir.join("cache.so");
        for path in [&exe_path, &allowed_path, &denied_path] {
            std::fs::write(path, b"not really an executable").expect("seed file");
        }

        let snapshot = StoresSnapshot {
            meta: SnapshotMeta {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                app_version: None,
                created_at: None,
            },
            state: StateSnapshot {
                model_time: 100,
                last_accounting_time: 100,
                exes: vec![ExeRecord {
                    path: exe_path.clone(),
                    total_running_time: 10,
                    last_seen_time: Some(100),
                }],
                maps: vec![
                    MapRecord {
                        path: allowed_path.clone(),
                        offset: 0,
                        length: 4096,
                        update_time: 100,
                    },
                    MapRecord {
                        path: denied_path.clone(),
                        offset: 0,
                        length: 4096,
                        update_time: 100,
                    },
                ],
                exe_maps: vec![
                    ExeMapRecord {
                        exe_path: exe_path.clone(),
                        map_key: MapKey::new(allowed_path.clone(), 0, 4096),
                    },
                    ExeMapRecord {
                        exe_path: exe_path.clone(),
                        map_key: MapKey::new(denied_path.clone(), 0, 4096),
                    },
                ],
                model: ModelState::default(),
            },
        };

        let hits = Arc::new(AtomicU32::new(0));
        let config = Config::default();
        let services = Services {
            scanner: Box::new(StaticScanner),
            admission: Box::new(DenyUnder {
                denied: denied_dir.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            model: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            repo: Box::new(FixedRepo(snapshot)),
            clock: Box::new(crate::clock::SystemClock),
        };

        let engine = PreloadEngine::load(config, services)
            .await
            .expect("load should succeed");

        let map_paths: HashSet<PathBuf> = engine
            .stores
            .maps
            .iter()
            .map(|(_, m)| PathBuf::from(m.path.as_ref()))
            .collect();

        assert!(
            map_paths.contains(&allowed_path),
            "allowed map should be retained"
        );
        assert!(
            !map_paths.contains(&denied_path),
            "denied map should be purged"
        );

        // Verify the exe-map link for the denied map was also cleaned up.
        let exe_key = ExeKey::new(exe_path.clone());
        let exe_id = engine.stores.exes.id_by_key(&exe_key).unwrap();
        let linked_maps: Vec<_> = engine.stores.exe_maps.maps_for_exe(exe_id).collect();
        assert_eq!(linked_maps.len(), 1, "only allowed map link should remain");
    }

    /// 最初の N 回のスキャンだけ失敗する情報源。
    ///
    /// 「一時的な失敗」を作るための道具。観測段は tick の中で最初に外部へ触る
    /// 場所なので、ここを落とせば tick 全体が `Err` になる。
    struct FlakyScanner {
        calls: Arc<AtomicU32>,
        fail_first: u32,
    }

    impl Scanner for FlakyScanner {
        fn scan(&mut self, _time: u64, _scan_id: u64) -> Result<Observation, Error> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call < self.fail_first {
                return Err(Error::Io(std::io::Error::other("transient scan failure")));
            }
            Ok(vec![])
        }
    }

    /// 保存を常に断る保管庫。DB が書けない状態の真似をする。
    struct FailingRepo;

    #[async_trait]
    impl StateRepository for FailingRepo {
        async fn load(&self) -> Result<StoresSnapshot, Error> {
            Ok(StoresSnapshot {
                meta: SnapshotMeta {
                    schema_version: SNAPSHOT_SCHEMA_VERSION,
                    app_version: None,
                    created_at: None,
                },
                state: StateSnapshot::default(),
            })
        }
        async fn save(&self, _snapshot: &StoresSnapshot) -> Result<(), Error> {
            Err(Error::Io(std::io::Error::other("disk is full")))
        }
    }

    fn recording_services(
        scanner: Box<dyn Scanner + Send + Sync>,
        repo: Box<dyn StateRepository + Send + Sync>,
    ) -> Services {
        let hits = Arc::new(AtomicU32::new(0));
        Services {
            scanner,
            admission: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            model: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            repo,
            clock: Box::new(crate::clock::SystemClock),
        }
    }

    /// 一定回数まわしてから停止させる。`run_until` は `&mut self` を取るので、
    /// エンジンを別タスクに移さず、止める側だけ別タスクにする。
    async fn run_until_scans(
        engine: &mut PreloadEngine,
        control_rx: mpsc::UnboundedReceiver<ControlEvent>,
        cancel: CancellationToken,
        calls: &Arc<AtomicU32>,
        want: u32,
    ) {
        let watcher = {
            let calls = calls.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                for _ in 0..5_000 {
                    if calls.load(Ordering::SeqCst) >= want {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                cancel.cancel();
            })
        };
        engine
            .run_until(cancel, control_rx)
            .await
            .expect("run_until");
        watcher.await.expect("watcher");
    }

    #[tokio::test]
    async fn a_transient_tick_failure_keeps_the_daemon_running() {
        // 回帰テスト: 観測の一時失敗でデーモン全体が終了していた。
        // 失敗は数えて継続し、プロセスは生き続けること。
        let mut config = Config::default();
        config.model.cycle = Duration::from_millis(5);

        let calls = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(FlakyScanner {
                calls: calls.clone(),
                fail_first: 3,
            }),
            Box::new(NoopRepository),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");

        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        run_until_scans(&mut engine, control_rx, cancel.clone(), &calls, 8).await;

        assert!(
            calls.load(Ordering::SeqCst) >= 8,
            "失敗した後も tick が回り続けること (calls={})",
            calls.load(Ordering::SeqCst)
        );
        let failures = engine.failures();
        assert_eq!(
            failures.ticks, 3,
            "失敗した回数が数えられている {failures:?}"
        );
        assert_eq!(failures.consecutive_ticks, 0, "成功で 0 に戻る");
    }

    #[tokio::test]
    async fn a_failing_save_keeps_the_daemon_running() {
        // 回帰テスト: 自動保存と `SaveNow` の失敗でデーモンが終了していた。
        // 保存が効かないのは痛いが高がってデーモンを止める理由にはならない。
        let mut config = Config::default();
        config.model.cycle = Duration::from_millis(5);
        config.persistence.autosave_interval = Some(Duration::from_secs(1));

        let calls = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(FlakyScanner {
                calls: calls.clone(),
                fail_first: 0,
            }),
            Box::new(FailingRepo),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");
        // 自動保存の締切を過ぎた状態から始める。
        engine.last_save = Instant::now() - Duration::from_secs(60);

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        // select! は準備の揃った枝をランダムに選ぶので、同じ要求を何度か入れる。
        for _ in 0..3 {
            control_tx
                .send(ControlEvent::SaveNow)
                .expect("control channel");
        }
        let cancel = CancellationToken::new();
        run_until_scans(&mut engine, control_rx, cancel.clone(), &calls, 12).await;

        let failures = engine.failures();
        assert!(failures.saves >= 1, "自動保存の失敗 {failures:?}");
        assert!(
            failures.controls >= 1,
            "手動保存（制御要求）の失敗 {failures:?}"
        );
        assert_eq!(failures.ticks, 0, "tick 自体は成功している {failures:?}");
    }

    /// 保存を数えるだけの保管庫。
    #[derive(Default)]
    struct CountingRepo {
        saves: Arc<AtomicU32>,
    }

    #[async_trait]
    impl StateRepository for CountingRepo {
        async fn load(&self) -> Result<StoresSnapshot, Error> {
            Ok(StoresSnapshot {
                meta: SnapshotMeta {
                    schema_version: SNAPSHOT_SCHEMA_VERSION,
                    app_version: None,
                    created_at: None,
                },
                state: StateSnapshot::default(),
            })
        }
        async fn save(&self, _snapshot: &StoresSnapshot) -> Result<(), Error> {
            self.saves.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_control_event_is_handled_during_the_inter_tick_sleep() {
        // 回帰テスト: tick と tick の間、制御要求は受け付けられていなかった。
        // 再読込も保存も、次の tick が来るまで最大 1 cycle（既定 20 秒）届かない。
        let mut config = Config::default();
        config.model.cycle = Duration::from_secs(30);
        config.persistence.save_on_shutdown = false;
        config.system.autosave = Duration::from_secs(3600);

        let saves = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(StaticScanner),
            Box::new(CountingRepo {
                saves: saves.clone(),
            }),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        // 最初の tick が眠りについたころに保存要求を入れる。
        let sender = {
            let tx = control_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = tx.send(ControlEvent::SaveNow);
            })
        };
        let stopper = {
            let cancel = cancel.clone();
            let saves = saves.clone();
            tokio::spawn(async move {
                for _ in 0..1_000 {
                    if saves.load(Ordering::SeqCst) >= 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                cancel.cancel();
            })
        };

        let started = Instant::now();
        engine
            .run_until(cancel, control_rx)
            .await
            .expect("run_until");
        let elapsed = started.elapsed();
        sender.await.expect("sender");
        stopper.await.expect("stopper");

        assert!(
            saves.load(Ordering::SeqCst) >= 1,
            "眠っているあいだの保存要求が効いていない"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "cycle（30 秒）を待たずに処理したこと (elapsed={elapsed:?})"
        );
    }

    #[tokio::test]
    async fn a_permanently_failing_tick_does_not_spin_the_cpu() {
        // 失敗が続くとき、次 tick までの sleep が飛んで熱ループになってはいけない。
        // `model.cycle` ぶんは待っていること。
        let mut config = Config::default();
        config.model.cycle = Duration::from_millis(120);

        let calls = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(FlakyScanner {
                calls: calls.clone(),
                fail_first: u32::MAX,
            }),
            Box::new(NoopRepository),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");

        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let started = Instant::now();
        run_until_scans(&mut engine, control_rx, cancel.clone(), &calls, 3).await;
        let elapsed = started.elapsed();

        assert_eq!(engine.failures().consecutive_ticks, 3);
        assert!(
            elapsed >= Duration::from_millis(200),
            "失敗しても cycle ぶんは寝ること (elapsed={elapsed:?})"
        );
    }

    /// SIGHUP（`ControlEvent::Reload`）で学習が消える回帰テスト。
    ///
    /// 再読み込みで組み立てられるモデルは常に**空**である。以前はそれをそのまま
    /// 差し替えていたので、SIGHUP を 1 回送ったあとの最初の保存で `model_state` が
    /// 0 行になった。観測の記帳（`exes` / `maps` / `exe_maps`）は `Stores` が持つので
    /// 無傷のまま、学習した辺だけが黙って消える。ログにも出ない。
    ///
    /// 実 DB を使うのは、壊れるのが「保存された行数」だから。内存のモデルだけを
    /// 見ていてもこのバグは分からず、被害は次回起動時に「学習がゼロから」で出る。
    #[tokio::test]
    async fn a_reload_does_not_wipe_the_learned_model_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("state.db");
        let mut config = Config::default();
        config.persistence.state_path = Some(db.clone());

        // 学習済みの DB を作る。辺は 3 本、指す exe は 4 つ実在させる。
        // 復元側はモデルの行をパスで exe に引き当てるので、引けない行は捨てられる。
        let seeded = 3usize;
        // exe は実在するパスにしておく。起動時の prune（`PreloadEngine::prune_missing`）
        // は map しか消さないが、モデルの行は exe をパスで指すので、実在させておけば
        // 引き当てが外れる経路そのものが無い。このテストが測るのはリロードでの消失。
        let exe_paths: Vec<PathBuf> = (0..4).map(|i| dir.path().join(format!("exe{i}"))).collect();
        for path in &exe_paths {
            std::fs::write(path, "#!/bin/sh\n").expect("seed exe file");
        }
        let seed = {
            // 空のモデルに名乗らせて、名前と版を借りる（テストから定数を触らない）。
            let probe = MarkovModel::new(&config).save_state(&Stores::default());
            let exes = exe_paths
                .iter()
                .enumerate()
                .map(|(i, path)| ExeRecord {
                    path: path.clone(),
                    total_running_time: 10 * i as u64,
                    last_seen_time: Some(1_000),
                })
                .collect();
            // Markov の行は 21 値（time_to_leave 4 + 遷移確率 4x4 + both_running_time 1）。
            // 形が違えばモデルが行を捨てるので、下の `before` の検査で分かる。
            let rows = (0..seeded)
                .map(|i| ModelRow {
                    keys: vec![exe_paths[i].clone(), exe_paths[i + 1].clone()],
                    values: vec![0.5; 21],
                })
                .collect();
            StoresSnapshot {
                meta: SnapshotMeta {
                    schema_version: SNAPSHOT_SCHEMA_VERSION,
                    app_version: None,
                    created_at: None,
                },
                state: StateSnapshot {
                    model_time: 1_000,
                    last_accounting_time: 1_000,
                    exes,
                    maps: Vec::new(),
                    exe_maps: Vec::new(),
                    model: ModelState {
                        name: probe.name,
                        version: probe.version,
                        rows,
                    },
                },
            }
        };
        {
            let repo = SqliteRepository::new(db.clone()).await.expect("seed repo");
            repo.save(&seed).await.expect("seed save");
        }

        let mut services = recording_services(
            Box::new(StaticScanner),
            Box::new(SqliteRepository::new(db.clone()).await.expect("repo")),
        );
        services.model = Box::new(MarkovModel::new(&config));
        let mut engine = PreloadEngine::load(config.clone(), services)
            .await
            .expect("load");

        engine.save().await.expect("save before reload");
        let before = model_rows(&db).await;
        assert_eq!(
            before, seeded,
            "シードした学習状態が DB から復元されていない（得られた行数={before}）"
        );

        // SIGHUP と同じ経路。`build_reload_bundle` は常に空のモデルを組み立てるので、
        // ここでも空のモデルを渡す（`build_model` の代わり）。
        let mut fresh = recording_services(Box::new(StaticScanner), Box::new(NoopRepository));
        fresh.model = Box::new(MarkovModel::new(&config));
        let bundle = ReloadBundle {
            config: config.clone(),
            admission: fresh.admission,
            updater: fresh.updater,
            model: fresh.model,
            planner: fresh.planner,
            prefetcher: fresh.prefetcher,
        };
        engine
            .handle_control(ControlEvent::Reload(Box::new(bundle)))
            .await
            .expect("reload");
        engine.save().await.expect("save after reload");

        let after = model_rows(&db).await;
        assert!(
            after >= before,
            "再読み込みで model_state が減った ({before} -> {after})。\
             空のモデルに差し替えたまま保存されている"
        );
    }

    /// DB に保存されたモデル状態の行数を数える。
    async fn model_rows(db: &Path) -> usize {
        let repo = SqliteRepository::new(db.to_path_buf())
            .await
            .expect("count repo");
        repo.load()
            .await
            .expect("count load")
            .state
            .model
            .rows
            .len()
    }
}
