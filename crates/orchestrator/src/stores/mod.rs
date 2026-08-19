#![forbid(unsafe_code)]

mod active_set;
mod exe_map_index;
mod exe_store;
mod map_store;

pub use active_set::ActiveSet;
pub use exe_map_index::ExeMapIndex;
pub use exe_store::ExeStore;
pub use map_store::MapStore;

use crate::domain::{ExeId, ExeKey, MapId, MapSegment};
use rustc_hash::FxHashSet;

/// 1 回の忘却で外れた数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Forgotten {
    pub exes: usize,
    pub maps: usize,
}

impl Forgotten {
    pub fn is_empty(self) -> bool {
        self.exes == 0 && self.maps == 0
    }
}

/// 観測の記帳。
///
/// 「何が存在し、何が何を使い、今どれが動いているか」だけを持つ。**予測モデルの
/// 状態はここに入らない。** Markov のエッジが以前ここにあったのは、訓練側と推論側の
/// 2 者が共有していたからだが、その 2 者は 1 つのモデルの両面であって、モデルが
/// まとめて持つのが正しい（`prediction::MarkovModel`）。
#[derive(Debug, Default)]
pub struct Stores {
    pub exes: ExeStore,
    pub maps: MapStore,
    pub exe_maps: ExeMapIndex,
    pub active: ActiveSet,
    pub model_time: u64,
    pub last_accounting_time: u64,
}

impl Stores {
    pub fn ensure_exe(&mut self, key: ExeKey) -> ExeId {
        self.exes.ensure(key)
    }

    pub fn ensure_map(&mut self, segment: MapSegment) -> MapId {
        self.maps.ensure(segment)
    }

    pub fn ensure_map_with_flag(&mut self, segment: MapSegment) -> (MapId, bool) {
        self.maps.ensure_with_flag(segment)
    }

    pub fn attach_map(&mut self, exe_id: ExeId, map_id: MapId) {
        self.exe_maps.attach(exe_id, map_id);
    }

    pub fn remove_map_by_key(&mut self, key: &crate::domain::MapKey) {
        if let Some(id) = self.maps.id_by_key(key) {
            self.exe_maps.detach_map(id);
            self.maps.remove(id);
        }
    }

    pub fn active_exes(&self) -> FxHashSet<ExeId> {
        self.active.exes()
    }

    /// `retention` のあいだ観測されなかった exe と map を外す。
    ///
    /// これが無いと記帳は増える一方だった。落ちるのは「ディスクから消えた」か
    /// 「`mapprefix` が禁じた」ものだけで、**古くなったから落とす経路が無かった**。
    /// 結果として観測済みの exe は永久に正のスコアを持ち、観測済みの map は
    /// 永久に prefetch の候補に残る。
    ///
    /// 判断材料:
    ///
    /// - exe は `last_seen_time`。毎 tick 更新される。`None`（一度も見た記録が
    ///   無い）は外す対象。
    /// - map は `update_time`。**どれか 1 つの exe がマップしていれば更新される**
    ///   ので、まだ誰かが使っているファイルは残る。誰も使わなくなって初めて古びる。
    /// - exe を外した結果どの exe からも参照されなくなった map も外す。参照が
    ///   無い map はスコアが必ず 0 になり、二度と予測されない。
    ///
    /// 活動集合に居る exe は対象外。`retention` を `active_window` より短く
    /// 設定しても、走っている exe が消えることはない。
    ///
    /// `retention == 0` は何もしない。
    ///
    /// これは**エンティティ単位**の忘却で、辺単位ではない。exe E と map M が
    /// 一度でも一緒に観測されれば、M が他の exe に使われ続けるかぎり
    /// (E, M) の辺は残る。辺の重みを減衰させるのは予測モデルの仕事。
    pub fn forget_stale(&mut self, now: u64, retention: u64) -> Forgotten {
        if retention == 0 {
            return Forgotten::default();
        }
        let cutoff = now.saturating_sub(retention);

        let active = self.active.exes();
        let stale_exes: Vec<ExeId> = self
            .exes
            .iter()
            .filter(|(id, exe)| {
                !active.contains(id) && exe.last_seen_time.is_none_or(|seen| seen < cutoff)
            })
            .map(|(id, _)| id)
            .collect();
        for id in &stale_exes {
            self.exe_maps.remove_exe(*id);
            self.exes.remove(*id);
        }

        let stale_maps: Vec<MapId> = {
            let exe_maps = &self.exe_maps;
            self.maps
                .iter()
                .filter(|(id, map)| {
                    map.update_time < cutoff || exe_maps.exes_for_map(*id).next().is_none()
                })
                .map(|(id, _)| id)
                .collect()
        };
        for id in &stale_maps {
            self.exe_maps.detach_map(*id);
            self.maps.remove(*id);
        }

        Forgotten {
            exes: stale_exes.len(),
            maps: stale_maps.len(),
        }
    }
}
