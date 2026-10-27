#![forbid(unsafe_code)]

//! プラグインとの通信の契約。
//!
//! 行区切り JSON（NDJSON）。デーモンがプラグインを子プロセスとして起動し、
//! stdin へ [`Hello`] を 1 行書き、stdout から [`PluginMessage`] を読み続ける。
//!
//! # なぜ NDJSON か
//!
//! 行という区切りしか取り決めが要らない。プラグインは Python でも Go でも C でも
//! 書けて、標準ライブラリだけで実装できる。status ソケットが既に同じ形式なので、
//! 読み手の道具も共有できる。
//!
//! # なぜ子プロセスか
//!
//! ソケットにすると、パスの取り決め・接続の認証・プロセスの生存管理が全部
//! 必要になる。子プロセスなら、起動と終了はデーモンが握り、権限は exec 前に
//! 落とせる。デーモンは root + `CAP_SYS_ADMIN` で動くので、第三者のコードを
//! 同じ特権で走らせないことには意味がある。

use crate::domain::MapSegment;
use crate::observation::{ObservationEvent, ObservationOrigin};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// プロトコルの版。互換性を壊す変更のときだけ上げる。
pub const PROTOCOL_VERSION: u32 = 1;

/// デーモンがプラグインへ最初に送る 1 行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// 常に `"hello"`。
    #[serde(rename = "type")]
    pub kind: String,
    pub protocol: u32,
    /// このプラグインに期待する役割。今は観測のみ。
    pub role: String,
}

impl Hello {
    pub fn observation_source() -> Self {
        Self {
            kind: "hello".to_string(),
            protocol: PROTOCOL_VERSION,
            role: "observation_source".to_string(),
        }
    }
}

/// プラグインからデーモンへの 1 行。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginMessage {
    /// 起動完了。イベントより前に 1 度だけ送る。
    Ready {
        name: String,
        protocol: u32,
        /// このプラグインが出すイベントの出所。
        ///
        /// 既定値を持たせないのは、`file_open` が精度計測の的中判定に直接効くため。
        /// 実際には open を観測していないプラグインが既定で `file_open` を名乗ると、
        /// precision が黙って水増しされる。宣言させるほうが安全側に倒れる。
        origin: PluginOrigin,
    },
    /// 実行ファイルを観測した。
    ExeSeen { path: PathBuf, pid: u32 },
    /// 実行ファイルが使うファイルを観測した。
    MapSeen {
        exe: PathBuf,
        path: PathBuf,
        /// バイト数。省略時はデーモンが `stat` で補う。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
    /// プラグイン側の異常。デーモンのログへ転送され、取りこぼしとして数えられる。
    Warning { message: String },
}

/// [`PluginMessage::Ready`] で宣言する出所。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginOrigin {
    /// 「今マップされている」。モデル更新には使えるが、的中判定には使えない。
    ProcMaps,
    /// 「今開かれた」。的中判定に使える。
    FileOpen,
}

impl From<PluginOrigin> for ObservationOrigin {
    fn from(origin: PluginOrigin) -> Self {
        match origin {
            PluginOrigin::ProcMaps => ObservationOrigin::ProcMaps,
            PluginOrigin::FileOpen => ObservationOrigin::FileOpen,
        }
    }
}

/// メッセージを観測イベントへ変換する。
///
/// 変換できないものは `None`。プラグインは信用できない入力源なので、パスの検査は
/// デーモン側で行う。フィルタ（prefix / minsize）は変わらず `AdmissionPolicy` の
/// 責務で、ここで行うのは「そもそもイベントとして成立するか」だけ。
pub fn to_event(
    message: PluginMessage,
    origin: ObservationOrigin,
    time: u64,
) -> Option<ObservationEvent> {
    match message {
        PluginMessage::ExeSeen { path, pid } => Some(ObservationEvent::ExeSeen {
            path: sanitize(path)?,
            pid,
            // プラグインが名乗った origin をそのまま使う。`proc_maps` と
            // 名乗ったなら「今マップされている」なので実行中、`file_open` なら
            // 「開いた」だけで、もう終了しているかもしれない。
            origin,
        }),
        PluginMessage::MapSeen { exe, path, size } => {
            let exe_path = sanitize(exe)?;
            let map_path = sanitize(path)?;
            // 長さ 0 のマップはモデルに入れても prefetch できない。プラグインが
            // size を省いた場合はデーモンが stat で補う。
            let size = match size {
                Some(size) => size,
                None => std::fs::metadata(&*map_path).ok()?.len(),
            };
            if size == 0 {
                return None;
            }
            let mut map = MapSegment::from_arc(map_path, 0, size, time);
            // open 由来は実行形式かどうかで学習が決まる（`observation::executable`）。
            // fanotify と同じ規則をプラグインにも当てる。マップ由来は調べない。
            if origin == ObservationOrigin::FileOpen {
                map.executable = crate::observation::executable::is_executable_path(&map.path);
            }
            Some(ObservationEvent::MapSeen {
                exe_path,
                map,
                origin,
            })
        }
        // Ready と Warning はイベントではない。呼び出し側が別に扱う。
        PluginMessage::Ready { .. } | PluginMessage::Warning { .. } => None,
    }
}

/// プラグインが渡したパスを検査する。
///
/// 相対パスと `(deleted)` を弾くのは `ProcfsSource` と同じ規則。プラグインは
/// デーモンの外で書かれるので、ここを通さないと相対パスがそのままモデルへ入り、
/// prefetch のたびに失敗する。
fn sanitize(path: PathBuf) -> Option<Arc<std::path::Path>> {
    if !path.has_root() {
        return None;
    }
    let text = path.to_str()?;
    if text.contains("(deleted)") {
        return None;
    }
    Some(Arc::from(path.as_path()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn parse(line: &str) -> PluginMessage {
        serde_json::from_str(line).expect("valid message")
    }

    #[test]
    fn hello_serializes_to_the_documented_shape() {
        let line = serde_json::to_string(&Hello::observation_source()).unwrap();
        assert_eq!(
            line,
            r#"{"type":"hello","protocol":1,"role":"observation_source"}"#
        );
    }

    #[test]
    fn ready_requires_an_explicit_origin() {
        // 既定値を持たせると、open を観測していないプラグインが file_open を
        // 名乗って precision を水増しできてしまう。
        let err =
            serde_json::from_str::<PluginMessage>(r#"{"type":"ready","name":"x","protocol":1}"#);
        assert!(err.is_err(), "origin の省略は受け付けない");

        let ok = parse(r#"{"type":"ready","name":"x","protocol":1,"origin":"file_open"}"#);
        assert_eq!(
            ok,
            PluginMessage::Ready {
                name: "x".into(),
                protocol: 1,
                origin: PluginOrigin::FileOpen,
            }
        );
    }

    #[test]
    fn exe_seen_parses() {
        let msg = parse(r#"{"type":"exe_seen","path":"/usr/bin/foo","pid":42}"#);
        let event = to_event(msg, ObservationOrigin::FileOpen, 0).expect("event");
        match event {
            ObservationEvent::ExeSeen { path, pid, origin } => {
                assert_eq!(&*path, Path::new("/usr/bin/foo"));
                assert_eq!(pid, 42);
                // プラグインが名乗った origin がそのまま載ること。`file_open` と
                // 名乗ったなら「開いた」だけで、実行中とは記帳されない。
                assert_eq!(origin, ObservationOrigin::FileOpen);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn map_seen_with_an_explicit_size_does_not_touch_the_filesystem() {
        // 存在しないパスでもサイズが与えられていればイベントになる。stat を
        // 省けるのは、プラグインが既に知っている情報を二度調べないため。
        let msg = parse(
            r#"{"type":"map_seen","exe":"/usr/bin/foo","path":"/nonexistent/x.so","size":4096}"#,
        );
        let event = to_event(msg, ObservationOrigin::FileOpen, 7).expect("event");
        match event {
            ObservationEvent::MapSeen { map, origin, .. } => {
                assert_eq!(map.length, 4096);
                assert_eq!(map.update_time, 7);
                assert_eq!(origin, ObservationOrigin::FileOpen);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn map_seen_without_a_size_is_filled_in_from_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.so");
        std::fs::write(&path, vec![0u8; 1234]).unwrap();

        let msg = PluginMessage::MapSeen {
            exe: PathBuf::from("/usr/bin/foo"),
            path: path.clone(),
            size: None,
        };
        let event = to_event(msg, ObservationOrigin::ProcMaps, 0).expect("event");
        match event {
            ObservationEvent::MapSeen { map, .. } => assert_eq!(map.length, 1234),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_file_open_map_is_checked_for_being_executable() {
        // open 由来は実行形式だけが学習される。プラグインにも fanotify と同じ規則を
        // 当てるため、デーモン側で調べる。
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "not code").unwrap();

        let executable = |path: &Path, origin| {
            let msg = PluginMessage::MapSeen {
                exe: PathBuf::from("/usr/bin/foo"),
                path: path.to_path_buf(),
                size: Some(8),
            };
            match to_event(msg, origin, 0).expect("event") {
                ObservationEvent::MapSeen { map, .. } => map.executable,
                other => panic!("unexpected: {other:?}"),
            }
        };
        assert!(executable(
            Path::new("/bin/sh"),
            ObservationOrigin::FileOpen
        ));
        assert!(!executable(&text, ObservationOrigin::FileOpen));
        // マップ由来は種類を問わず学習するので、調べない。
        assert!(!executable(
            Path::new("/bin/sh"),
            ObservationOrigin::ProcMaps
        ));
    }

    #[test]
    fn a_missing_file_without_a_size_produces_no_event() {
        let msg = PluginMessage::MapSeen {
            exe: PathBuf::from("/usr/bin/foo"),
            path: PathBuf::from("/nonexistent/x.so"),
            size: None,
        };
        assert!(to_event(msg, ObservationOrigin::FileOpen, 0).is_none());
    }

    #[test]
    fn a_zero_length_map_produces_no_event() {
        // モデルに入れても prefetch できない。
        let msg = PluginMessage::MapSeen {
            exe: PathBuf::from("/usr/bin/foo"),
            path: PathBuf::from("/x.so"),
            size: Some(0),
        };
        assert!(to_event(msg, ObservationOrigin::FileOpen, 0).is_none());
    }

    #[test]
    fn relative_paths_are_rejected() {
        // プラグインはデーモンの外で書かれる。相対パスをそのまま入れると、
        // prefetch のたびに解決できず失敗し続ける。
        for line in [
            r#"{"type":"exe_seen","path":"bin/foo","pid":1}"#,
            r#"{"type":"map_seen","exe":"bin/foo","path":"/lib/x.so","size":1}"#,
            r#"{"type":"map_seen","exe":"/usr/bin/foo","path":"lib/x.so","size":1}"#,
        ] {
            assert!(
                to_event(parse(line), ObservationOrigin::FileOpen, 0).is_none(),
                "受け付けてはいけない: {line}"
            );
        }
    }

    #[test]
    fn deleted_paths_are_rejected() {
        let msg = PluginMessage::MapSeen {
            exe: PathBuf::from("/usr/bin/foo"),
            path: PathBuf::from("/lib/x.so (deleted)"),
            size: Some(4096),
        };
        assert!(to_event(msg, ObservationOrigin::FileOpen, 0).is_none());
    }

    #[test]
    fn ready_and_warning_are_not_events() {
        let ready = parse(r#"{"type":"ready","name":"x","protocol":1,"origin":"proc_maps"}"#);
        assert!(to_event(ready, ObservationOrigin::ProcMaps, 0).is_none());

        let warning = parse(r#"{"type":"warning","message":"queue full"}"#);
        assert!(to_event(warning, ObservationOrigin::ProcMaps, 0).is_none());
    }

    #[test]
    fn an_unknown_message_type_fails_to_parse() {
        // 将来の版が増やしたメッセージを黙って無視するより、読めないことを
        // 検出できたほうがよい（呼び出し側が版の不一致として報告する）。
        assert!(serde_json::from_str::<PluginMessage>(r#"{"type":"future_thing"}"#).is_err());
    }

    #[test]
    fn origin_maps_onto_the_internal_tag() {
        assert_eq!(
            ObservationOrigin::from(PluginOrigin::FileOpen),
            ObservationOrigin::FileOpen
        );
        assert_eq!(
            ObservationOrigin::from(PluginOrigin::ProcMaps),
            ObservationOrigin::ProcMaps
        );
    }

    #[test]
    fn messages_roundtrip() {
        let messages = [
            PluginMessage::Ready {
                name: "demo".into(),
                protocol: PROTOCOL_VERSION,
                origin: PluginOrigin::FileOpen,
            },
            PluginMessage::ExeSeen {
                path: PathBuf::from("/usr/bin/foo"),
                pid: 1,
            },
            PluginMessage::MapSeen {
                exe: PathBuf::from("/usr/bin/foo"),
                path: PathBuf::from("/lib/x.so"),
                size: Some(10),
            },
            PluginMessage::Warning {
                message: "x".into(),
            },
        ];
        for message in messages {
            let line = serde_json::to_string(&message).unwrap();
            assert!(!line.contains('\n'), "NDJSON の 1 行に改行は入らない");
            assert_eq!(
                serde_json::from_str::<PluginMessage>(&line).unwrap(),
                message
            );
        }
    }
}
