#![forbid(unsafe_code)]

//! The contract for communicating with plugins.
//!
//! Newline-delimited JSON (NDJSON). The daemon starts the plugin as a child process, writes
//! one [`Hello`] line to its stdin, and keeps reading [`PluginMessage`] from its stdout.
//!
//! # Why NDJSON
//!
//! The only convention needed is the line as a delimiter. A plugin can be written in Python,
//! Go or C, and implemented with the standard library alone. The status socket already uses
//! the same format, so readers' tools can be shared too.
//!
//! # Why a child process
//!
//! A socket would need a convention for the path, authentication of connections, and
//! management of process lifetime. With a child process the daemon controls start and exit,
//! and privileges can be dropped before exec. The daemon runs as root + `CAP_SYS_ADMIN`, so
//! not running third-party code with the same privileges matters.

use crate::domain::MapSegment;
use crate::observation::{ObservationEvent, ObservationOrigin};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// Protocol version. Bumped only for changes that break compatibility.
pub const PROTOCOL_VERSION: u32 = 1;

/// The first line the daemon sends to the plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Always `"hello"`.
    #[serde(rename = "type")]
    pub kind: String,
    pub protocol: u32,
    /// The role expected of this plugin. Only observation for now.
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

/// One line from the plugin to the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginMessage {
    /// Startup complete. Sent exactly once, before any events.
    Ready {
        name: String,
        protocol: u32,
        /// The origin of the events this plugin produces.
        ///
        /// It has no default because `file_open` directly affects hit judgement in accuracy
        /// measurement. If a plugin that does not actually observe opens claimed `file_open`
        /// by default, precision would be silently inflated. Requiring a declaration errs on
        /// the safe side.
        origin: PluginOrigin,
    },
    /// An executable was observed.
    ExeSeen { path: PathBuf, pid: u32 },
    /// A file used by an executable was observed.
    MapSeen {
        exe: PathBuf,
        path: PathBuf,
        /// Size in bytes. If omitted, the daemon fills it in with `stat`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
    },
    /// A problem on the plugin side. Forwarded to the daemon's log and counted as dropped.
    Warning { message: String },
}

/// The origin declared in [`PluginMessage::Ready`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginOrigin {
    /// "Mapped now". Usable for model updates, but not for hit judgement.
    ProcMaps,
    /// "Opened now". Usable for hit judgement.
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

/// Convert a message into an observation event.
///
/// `None` for anything that cannot be converted. Plugins are an untrusted input source, so
/// paths are checked on the daemon side. Filtering (prefix / minsize) remains the
/// responsibility of `AdmissionPolicy`; all this does is check "whether it forms an event at
/// all".
pub fn to_event(
    message: PluginMessage,
    origin: ObservationOrigin,
    time: u64,
) -> Option<ObservationEvent> {
    match message {
        PluginMessage::ExeSeen { path, pid } => Some(ObservationEvent::ExeSeen {
            path: sanitize(path)?,
            pid,
            // Use the origin the plugin claimed as is. If it claimed `proc_maps`, it is
            // "mapped now" and so running; if `file_open`, it only "opened" and may already
            // have exited.
            origin,
        }),
        PluginMessage::MapSeen { exe, path, size } => {
            let exe_path = sanitize(exe)?;
            let map_path = sanitize(path)?;
            // A zero-length map cannot be prefetched even if put into the model. If the
            // plugin omitted the size, the daemon fills it in with stat.
            let size = match size {
                Some(size) => size,
                None => std::fs::metadata(&*map_path).ok()?.len(),
            };
            if size == 0 {
                return None;
            }
            let mut map = MapSegment::from_arc(map_path, 0, size, time);
            // For open origin, whether it is learned depends on whether it is an executable
            // (`observation::executable`). The same rule as fanotify applies to plugins. Map
            // origin is not checked.
            if origin == ObservationOrigin::FileOpen {
                map.executable = crate::observation::executable::is_executable_path(&map.path);
            }
            Some(ObservationEvent::MapSeen {
                exe_path,
                map,
                origin,
            })
        }
        // Ready and Warning are not events. The caller handles them separately.
        PluginMessage::Ready { .. } | PluginMessage::Warning { .. } => None,
    }
}

/// Check a path passed by a plugin.
///
/// Rejecting relative paths and `(deleted)` is the same rule as `ProcfsSource`. Plugins are
/// written outside the daemon, so without this check relative paths would go straight into
/// the model and fail on every prefetch.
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
        // With a default, a plugin that does not observe opens could claim file_open and
        // inflate precision.
        let err =
            serde_json::from_str::<PluginMessage>(r#"{"type":"ready","name":"x","protocol":1}"#);
        assert!(err.is_err(), "omitting origin is not accepted");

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
                // The origin the plugin claimed is carried as is. If it claimed `file_open`,
                // it only "opened" and is not accounted as running.
                assert_eq!(origin, ObservationOrigin::FileOpen);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn map_seen_with_an_explicit_size_does_not_touch_the_filesystem() {
        // Even a nonexistent path becomes an event if a size is given. stat can be skipped
        // so that information the plugin already knows is not looked up twice.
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
        // For open origin only executables are learned. The daemon checks this so that the
        // same rule as fanotify applies to plugins.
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
        // Map origin is learned whatever the type, so it is not checked.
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
        // It cannot be prefetched even if put into the model.
        let msg = PluginMessage::MapSeen {
            exe: PathBuf::from("/usr/bin/foo"),
            path: PathBuf::from("/x.so"),
            size: Some(0),
        };
        assert!(to_event(msg, ObservationOrigin::FileOpen, 0).is_none());
    }

    #[test]
    fn relative_paths_are_rejected() {
        // Plugins are written outside the daemon. Relative paths taken as is could not be
        // resolved on any prefetch and would keep failing.
        for line in [
            r#"{"type":"exe_seen","path":"bin/foo","pid":1}"#,
            r#"{"type":"map_seen","exe":"bin/foo","path":"/lib/x.so","size":1}"#,
            r#"{"type":"map_seen","exe":"/usr/bin/foo","path":"lib/x.so","size":1}"#,
        ] {
            assert!(
                to_event(parse(line), ObservationOrigin::FileOpen, 0).is_none(),
                "must not be accepted: {line}"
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
        // Better to detect that a message cannot be read than to silently ignore messages a
        // future version added (the caller reports it as a version mismatch).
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
            assert!(!line.contains('\n'), "an NDJSON line contains no newline");
            assert_eq!(
                serde_json::from_str::<PluginMessage>(&line).unwrap(),
                message
            );
        }
    }
}
