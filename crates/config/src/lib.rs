#![forbid(unsafe_code)]

mod error;
mod memory_policy;
mod model;
mod persistence;
mod plugin;
mod sort_strategy;
mod system;

pub use error::Error;
pub use memory_policy::MemoryPolicy;
pub use model::{DeltaPolicy, Model, ModelKind};
pub use persistence::Persistence;
pub use plugin::{PluginSpec, PredictorSpec};
pub use sort_strategy::SortStrategy;
pub use system::System;

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub model: Model,
    pub system: System,
    pub persistence: Persistence,
}

impl Config {
    /// Load configuration from a TOML file. Missing fields are filled with defaults.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path)?;
        let mut config: Config = toml_edit::de::from_str(&text)?;
        config.apply_defaults();
        config.validate()?;
        Ok(config)
    }

    /// Save configuration to a TOML file.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        let toml = toml_edit::ser::to_string_pretty(self)?;
        std::fs::write(path, toml)?;
        Ok(())
    }

    /// Load configuration from multiple TOML files. Later files override earlier ones.
    pub fn load_multiple<T, U>(paths: U) -> Result<Self, Error>
    where
        T: AsRef<Path>,
        U: IntoIterator<Item = T>,
    {
        let mut merged = toml_edit::DocumentMut::new();
        for path in paths {
            let path = path.as_ref();
            if !path.exists() {
                continue;
            }
            let text = std::fs::read_to_string(path)?;
            let doc: toml_edit::DocumentMut = text.parse()?;
            merge_document(&mut merged, doc);
        }
        let mut config: Config = toml_edit::de::from_str(&merged.to_string())?;
        config.apply_defaults();
        config.validate()?;
        Ok(config)
    }

    /// 読めてしまったが動くはずのない設定を弾く。
    ///
    /// 構文が通ることと、デーモンがまともに動けることは別。ここで落とすのは
    /// 「起動した瞬間に壊れている」とだけ分かる値に限定する。実行中に分かりうる
    /// 値（ディスク残量など）はここで止めない。
    pub fn validate(&self) -> Result<(), Error> {
        // tick は 1 回まわると `cycle` ぶん寝る。0 だと休まず回り続けて
        // CPU 1 コアを飽和させる。実際に観測されている。
        if self.model.cycle < std::time::Duration::from_secs(1) {
            return Err(Error::CycleTooSmall(format!("{:?}", self.model.cycle)));
        }
        Ok(())
    }

    fn apply_defaults(&mut self) {
        // Ensure vectors are sorted for prefix matching semantics.
        self.system.exeprefix.sort();
        self.system.mapprefix.sort();
    }
}

fn merge_document(target: &mut toml_edit::DocumentMut, source: toml_edit::DocumentMut) {
    for (key, item) in source.iter() {
        merge_item(
            target.entry(key).or_insert(toml_edit::Item::None),
            item.clone(),
        );
    }
}

fn merge_item(target: &mut toml_edit::Item, source: toml_edit::Item) {
    use toml_edit::Item;
    match (target, source) {
        (Item::Table(target_table), Item::Table(source_table)) => {
            for (key, item) in source_table.iter() {
                merge_item(target_table.entry(key).or_insert(Item::None), item.clone());
            }
        }
        (Item::ArrayOfTables(target_array), Item::ArrayOfTables(source_array)) => {
            for table in source_array.iter() {
                target_array.push(table.clone());
            }
        }
        (target_item, source_item) => {
            *target_item = source_item;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut config = Config::default();
        config.apply_defaults();
        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();

        assert_eq!(config, loaded);
    }

    /// `cycle = 0` は構文として通るが、デーモンはまともに動かない。
    ///
    /// tick は 1 回まわると cycle ぶん寝るだけで、0 だと休まず回り続けて
    /// CPU 1 コアを飽和させる。実際に観測されたので、起動時に落とす。
    #[test]
    fn a_zero_cycle_is_refused_at_load_time() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[model]\ncycle = 0\n").unwrap();

        let err = Config::load(&path).expect_err("cycle = 0 must be refused");
        let text = err.to_string();
        assert!(text.contains("cycle"), "{text}");
        assert!(text.contains("1 second"), "{text}");
    }

    #[test]
    fn a_sub_second_cycle_is_refused_too() {
        // 1 秒未満は `model_time` を 1 tick で 1 秒も進められない。
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[model]\ncycle = 0.5\n").unwrap();
        assert!(Config::load(&path).is_err());
    }

    #[test]
    fn a_one_second_cycle_is_accepted() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[model]\ncycle = 1\n").unwrap();
        let config = Config::load(&path).expect("cycle = 1 is the minimum, not a mistake");
        assert_eq!(config.model.cycle, Duration::from_secs(1));
    }

    /// `prefetch_concurrency` を省略すると **1** になる。
    ///
    /// ドキュメントは以前「省略で全コア」と書いていたが、そうではない。
    /// `System` はコンテナに `#[serde(default)]` が付いていて、欠けたフィールドは
    /// `System::default()` から埋まる。そこでは `Some(1)`。`None`（=全コア）は
    /// TOML からは作れず、プログラムから組み立てるときだけ reachable。
    #[test]
    fn omitting_prefetch_concurrency_means_one_worker() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[system]\ndoscan = true\n").unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.system.prefetch_concurrency, Some(1));
        assert_eq!(Config::default().system.prefetch_concurrency, Some(1));
    }

    #[test]
    fn an_explicit_prefetch_concurrency_is_kept() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[system]\nprefetch_concurrency = 4\n").unwrap();
        assert_eq!(
            Config::load(&path).unwrap().system.prefetch_concurrency,
            Some(4)
        );

        std::fs::write(&path, "[system]\nprefetch_concurrency = 0\n").unwrap();
        // 0 は「prefetch を一切しない」。
        assert_eq!(
            Config::load(&path).unwrap().system.prefetch_concurrency,
            Some(0)
        );
    }

    #[test]
    fn the_default_cycle_passes_validation() {
        Config::default().validate().expect("defaults are valid");
    }

    #[test]
    fn load_multiple_refuses_a_zero_cycle() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.toml");
        std::fs::write(&path, "[model]\ncycle = 0\n").unwrap();
        assert!(Config::load_multiple([path]).is_err());
    }

    #[test]
    fn load_multiple_merges() {
        let dir = tempdir().unwrap();
        let path1 = dir.path().join("a.toml");
        let path2 = dir.path().join("b.toml");

        std::fs::write(&path1, "[model]\ncycle = 60\n[system]\ndoscan = false\n").unwrap();
        std::fs::write(&path2, "[persistence]\nautosave_interval = 120\n").unwrap();

        let cfg = Config::load_multiple([path1, path2]).unwrap();
        assert_eq!(cfg.model.cycle, Duration::from_secs(60));
        assert!(!cfg.system.doscan);
        assert_eq!(
            cfg.persistence.autosave_interval,
            Some(Duration::from_secs(120))
        );
    }

    #[test]
    fn the_model_kind_and_its_settings_are_read() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.toml");
        std::fs::write(
            &path,
            "[model]\nkind = \"delta\"\n[model.delta]\nmemory = 3600\n",
        )
        .unwrap();

        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.model.kind, ModelKind::Delta);
        assert_eq!(cfg.model.delta.memory, Duration::from_secs(3600));

        let defaults = Config::default();
        assert_eq!(defaults.model.kind, ModelKind::Markov, "既定は従来どおり");
        assert_eq!(
            defaults.model.delta.memory,
            Duration::from_secs(7 * 24 * 60 * 60)
        );
    }
}
