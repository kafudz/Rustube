//! Read-only importer for the legacy Electron app's NeDB datafiles.
//!
//! The legacy app stores data under Electron's `userData` directory
//! (`~/.config/FreeTube/` on Linux) as NeDB files: `profiles.db`,
//! `history.db`, `settings.db`, … (see `src/datastores/index.js`).
//!
//! NeDB's on-disk format is append-only JSON Lines: every insert/update
//! appends one JSON document per line and the *last* line for a given `_id`
//! wins; deletes append `{"_id": …, "$$deleted": true}`. That makes a
//! dependency-free replay importer possible: parse lines, keep last doc per
//! `_id`, honour `$$deleted`, merge `$set` updates onto the previous doc.
//!
//! Honest limitation: standalone `$push`/`$pull`/`$unset` lines cannot be
//! replayed without reimplementing NeDB's update engine. They are counted
//! in the report and skipped; in practice `@seald-io/nedb` persists a full
//! replacement document for most updates, and a later full line supersedes
//! any skipped operator line. Record counts in the report let the user
//! verify the import instead of trusting it blindly.
//!
//! This module only ever *reads* the legacy files. It never opens them for
//! writing, never compacts/migrates them in place.

use crate::model::{Channel, HistoryEntry};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Default, Clone)]
pub struct ImportReport {
    pub subscription_count: usize,
    pub history_count: usize,
    /// Legacy files that did not exist (import continues without them).
    pub missing_files: Vec<String>,
    /// Lines that were not valid JSON (e.g. truncated last line from a crash).
    pub malformed_lines: usize,
    /// `$push`/`$pull`/`$unset` update lines we cannot replay (see module docs).
    pub skipped_operator_lines: usize,
}

#[derive(Debug, Default, Clone)]
pub struct ImportData {
    pub channels: Vec<Channel>,
    pub history: Vec<HistoryEntry>,
    pub report: ImportReport,
}

/// Directory the Electron app used for its NeDB stores.
///
/// `FREETUBE_LEGACY_USER_DATA` overrides it (portable builds / tests).
/// Otherwise: `<config_dir>/FreeTube`, which matches Electron's `userData`
/// on Linux (`~/.config/FreeTube`), macOS
/// (`~/Library/Application Support/FreeTube`) and Windows (`%APPDATA%\FreeTube`).
pub fn legacy_user_data_dir() -> PathBuf {
    if let Some(override_path) = std::env::var_os("FREETUBE_LEGACY_USER_DATA") {
        return PathBuf::from(override_path);
    }
    dirs::config_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
        .join("FreeTube")
}

#[derive(Default)]
struct NedbReplay {
    /// `_id` -> latest document, insertion-ordered by first appearance.
    docs: HashMap<String, Value>,
    order: Vec<String>,
    malformed_lines: usize,
    skipped_operator_lines: usize,
}

impl NedbReplay {
    fn replay(&mut self, contents: &str) {
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let doc: Value = match serde_json::from_str(line) {
                Ok(doc) => doc,
                Err(_) => {
                    self.malformed_lines += 1;
                    continue;
                }
            };
            let Some(obj) = doc.as_object() else {
                self.malformed_lines += 1;
                continue;
            };
            // Index-creation markers carry no user data.
            if obj.contains_key("$$indexCreated") || obj.contains_key("$$type") {
                continue;
            }
            let Some(id) = obj.get("_id").and_then(Value::as_str) else {
                self.malformed_lines += 1;
                continue;
            };

            if obj.get("$$deleted").and_then(Value::as_bool) == Some(true) {
                self.docs.remove(id);
                self.order.retain(|existing| existing != id);
                continue;
            }

            if obj.contains_key("$set") {
                // Field-level update: merge ($set) onto the previous doc.
                // Dotted keys (`"a.b"`) would need path setting — skip those
                // keys rather than writing a literal dotted key.
                let entry = self.docs.entry(id.to_owned()).or_insert_with(|| {
                    self.order.push(id.to_owned());
                    Value::Object(serde_json::Map::new())
                });
                if let (Some(entry_obj), Some(set_obj)) =
                    (entry.as_object_mut(), obj["$set"].as_object())
                {
                    for (key, value) in set_obj {
                        if !key.contains('.') {
                            entry_obj.insert(key.clone(), value.clone());
                        }
                    }
                }
                continue;
            }

            if obj
                .keys()
                .any(|k| matches!(k.as_str(), "$push" | "$pull" | "$unset" | "$inc"))
            {
                self.skipped_operator_lines += 1;
                continue;
            }

            // Full replacement document: last write wins.
            if !self.docs.contains_key(id) {
                self.order.push(id.to_owned());
            }
            self.docs.insert(id.to_owned(), doc);
        }
    }

    fn into_docs(self) -> Vec<Value> {
        self.order
            .iter()
            .filter_map(|id| self.docs.get(id).cloned())
            .collect()
    }
}

fn load_nedb(dir: &Path, file_name: &str, report: &mut ImportReport) -> Vec<Value> {
    let path = dir.join(file_name);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            report.missing_files.push(file_name.to_owned());
            return Vec::new();
        }
        Err(error) => {
            // Unreadable (permissions etc.): record as missing-ish and carry
            // on with the other files instead of failing the whole import.
            report
                .missing_files
                .push(format!("{file_name} (unreadable: {error})"));
            return Vec::new();
        }
    };
    let mut replay = NedbReplay::default();
    replay.replay(&contents);
    report.malformed_lines += replay.malformed_lines;
    report.skipped_operator_lines += replay.skipped_operator_lines;
    replay.into_docs()
}

/// Import subscriptions (union over all legacy profiles) and watch history
/// from `dir`. Settings are deliberately not imported: `bounds` window
/// geometry and Electron-era keys do not port.
pub fn import_from(dir: &Path) -> Result<ImportData> {
    let mut data = ImportData::default();

    // --- profiles.db -> subscriptions -------------------------------------
    // Shape: {_id, name, bgColor, textColor, subscriptions: [{id, name, thumbnail}]}
    let profiles = load_nedb(dir, "profiles.db", &mut data.report);
    let mut seen_channels = std::collections::HashSet::new();
    for profile in &profiles {
        let Some(subs) = profile.get("subscriptions").and_then(Value::as_array) else {
            continue;
        };
        for sub in subs {
            let Some(id) = sub.get("id").and_then(Value::as_str) else {
                continue;
            };
            let id = id.trim();
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                continue;
            }
            if !seen_channels.insert(id.to_owned()) {
                continue;
            }
            let name = sub
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(id)
                .to_owned();
            data.channels.push(Channel {
                id: id.to_owned(),
                name,
                thumbnail: sub
                    .get("thumbnail")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            });
        }
    }
    data.report.subscription_count = data.channels.len();

    // --- history.db -> history --------------------------------------------
    // Shape (src/datastores/handlers/base.js `History`, records built in the
    // renderer): {videoId, title, author, authorId, timeWatched,
    // lengthSeconds, viewCount, watchProgress?, …}
    let history = load_nedb(dir, "history.db", &mut data.report);
    let mut seen_videos = std::collections::HashSet::new();
    for record in &history {
        let Some(video_id) = record.get("videoId").and_then(Value::as_str) else {
            continue;
        };
        let video_id = video_id.trim();
        if !crate::ytdlp::is_valid_video_id(video_id) || !seen_videos.insert(video_id.to_owned()) {
            continue;
        }
        data.history.push(HistoryEntry {
            video_id: video_id.to_owned(),
            title: record
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled video")
                .to_owned(),
            author: record
                .get("author")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            author_id: record
                .get("authorId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            time_watched: record
                .get("timeWatched")
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as i64,
            duration: record.get("lengthSeconds").and_then(Value::as_f64),
            view_count: record.get("viewCount").and_then(Value::as_u64),
        });
    }
    // Newest first, matching the legacy `History.find()` sort.
    data.history
        .sort_by_key(|entry| std::cmp::Reverse(entry.time_watched));
    data.report.history_count = data.history.len();

    Ok(data)
}

pub fn import() -> Result<ImportData> {
    let dir = legacy_user_data_dir();
    import_from(&dir)
        .with_context(|| format!("could not import legacy data from {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture_dir(lines_by_file: &[(&str, &str)]) -> PathBuf {
        // Unique per call: tests run in parallel by default, and a shared
        // temp dir lets one test's fixture files leak into another's.
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("freetube-importer-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, lines) in lines_by_file {
            let mut file = std::fs::File::create(dir.join(name)).unwrap();
            file.write_all(lines.as_bytes()).unwrap();
        }
        dir
    }

    #[test]
    fn replays_last_write_wins_and_deletes() {
        let mut replay = NedbReplay::default();
        replay.replay(
            "{\"_id\":\"UC1\",\"name\":\"Old\"}\n\
             {\"_id\":\"UC2\",\"name\":\"Gone\"}\n\
             {\"_id\":\"UC1\",\"name\":\"New\"}\n\
             {\"_id\":\"UC2\",\"$$deleted\":true}\n\
             {\"$$indexCreated\":{\"fieldName\":\"videoId\"}}\n\
             not-json-truncated",
        );
        let malformed = replay.malformed_lines;
        let docs = replay.into_docs();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0]["name"], "New");
        assert_eq!(malformed, 1);
    }

    #[test]
    fn extracts_subscriptions_and_history() {
        let dir = fixture_dir(&[
            (
                "profiles.db",
                "{\"_id\":\"mainProfile\",\"name\":\"All Channels\",\"subscriptions\":[\
                 {\"id\":\"UCaaaaaaaaaaaaaaaaaaaa\",\"name\":\"Chan A\"},\
                 {\"id\":\"UCaaaaaaaaaaaaaaaaaaaa\",\"name\":\"Dup\"},\
                 {\"id\":\"bad/id\",\"name\":\"Evil\"}]}",
            ),
            (
                "history.db",
                "{\"_id\":\"x1\",\"videoId\":\"dQw4w9WgXcQ\",\"title\":\"Song\",\"author\":\"Chan\",\"authorId\":\"UCaaaaaaaaaaaaaaaaaaaa\",\"timeWatched\":1700000000000,\"lengthSeconds\":212}",
            ),
        ]);
        let data = import_from(&dir).unwrap();
        assert_eq!(data.channels.len(), 1);
        assert_eq!(data.channels[0].name, "Chan A");
        assert_eq!(data.history.len(), 1);
        assert_eq!(data.history[0].duration, Some(212.0));
        assert!(data.report.missing_files.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_files_are_reported_not_fatal() {
        let dir = fixture_dir(&[]);
        let data = import_from(&dir).unwrap();
        assert_eq!(data.report.missing_files.len(), 2); // profiles.db, history.db
        assert_eq!(data.report.subscription_count, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
