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

use crate::model::{
    Channel, FeedVideo, HistoryEntry, Playlist, PlaylistVideo, Profile, SearchHistoryEntry,
};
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
    pub profile_count: usize,
    pub playlist_count: usize,
    pub playlist_video_count: usize,
    pub search_history_count: usize,
    pub feed_video_count: usize,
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
    pub profiles: Vec<Profile>,
    pub playlists: Vec<Playlist>,
    pub search_history: Vec<SearchHistoryEntry>,
    pub feed_cache: std::collections::BTreeMap<String, Vec<FeedVideo>>,
    /// Portable subset of legacy `settings.db` (everything else — window
    /// bounds, Electron-era keys — is deliberately not ported).
    pub settings_hint: SettingsHint,
    pub report: ImportReport,
}

#[derive(Debug, Default, Clone)]
pub struct SettingsHint {
    /// From legacy `defaultQuality` (e.g. `"1080"`), when numeric.
    pub max_height: Option<u32>,
    /// From legacy `defaultProfile`.
    pub active_profile: Option<String>,
}

/// NeDB dates surface in JSONL as numbers, numeric strings (legacy
/// `published` fields), or `{"$$date": <ms>}` objects. Accept all three.
fn as_i64_ms(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Object(obj) => obj.get("$$date").and_then(as_i64_ms),
        _ => None,
    }
}

fn str_field<'a>(doc: &'a Value, key: &str) -> &'a str {
    doc.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Directory the Electron app used for its NeDB stores.
///
/// `VEYTUNE_LEGACY_USER_DATA` overrides it (portable builds / tests);
/// the pre-rename `RUSTUBE_`/`FREETUBE_` spellings are still honoured.
/// Otherwise: `<config_dir>/FreeTube`, which matches Electron's `userData`
/// on Linux (`~/.config/FreeTube`), macOS
/// (`~/Library/Application Support/FreeTube`) and Windows (`%APPDATA%\FreeTube`).
pub fn legacy_user_data_dir() -> PathBuf {
    if let Some(override_path) = std::env::var_os("VEYTUNE_LEGACY_USER_DATA")
        .or_else(|| std::env::var_os("RUSTUBE_LEGACY_USER_DATA"))
        .or_else(|| std::env::var_os("FREETUBE_LEGACY_USER_DATA"))
    {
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

/// Import all six legacy stores from `dir` (missing files are reported,
/// not fatal): profiles (+ subscription union), history, playlists,
/// search history, subscription cache, and the portable settings subset.
pub fn import_from(dir: &Path) -> Result<ImportData> {
    let mut data = ImportData::default();

    // --- profiles.db -> profiles + subscriptions ---------------------------
    // Shape: {_id, name, bgColor, textColor, subscriptions: [{id, name, thumbnail}]}
    let profiles = load_nedb(dir, "profiles.db", &mut data.report);
    let mut seen_channels = std::collections::HashSet::new();
    for profile in &profiles {
        let profile_id = str_field(profile, "_id").trim().to_owned();
        let mut channel_ids = Vec::new();
        let subs = profile
            .get("subscriptions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for sub in &subs {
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
            if !channel_ids.iter().any(|existing| existing == id) {
                channel_ids.push(id.to_owned());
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
        if !profile_id.is_empty() {
            data.profiles.push(Profile {
                id: profile_id,
                name: str_field(profile, "name").trim().to_owned(),
                bg_color: str_field(profile, "bgColor").to_owned(),
                text_color: str_field(profile, "textColor").to_owned(),
                channel_ids,
            });
        }
    }
    data.report.subscription_count = data.channels.len();
    data.report.profile_count = data.profiles.len();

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
            // Legacy timeWatched is epoch milliseconds; normalise to
            // seconds (the native recorder's unit) for age display/sorting.
            time_watched: {
                let raw = record
                    .get("timeWatched")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as i64;
                if raw > 100_000_000_000 {
                    raw / 1000
                } else {
                    raw
                }
            },
            duration: record.get("lengthSeconds").and_then(Value::as_f64),
            view_count: record.get("viewCount").and_then(Value::as_u64),
            watch_progress: None,
        });
    }
    // Newest first, matching the legacy `History.find()` sort.
    data.history
        .sort_by_key(|entry| std::cmp::Reverse(entry.time_watched));
    data.report.history_count = data.history.len();

    // --- playlists.db -> playlists -----------------------------------------
    // Shape: {_id, playlistName, description, protected, createdAt,
    // lastUpdatedAt, videos: [{videoId, title, author, authorId,
    // lengthSeconds, timeAdded, playlistItemId, …}]}
    let playlists = load_nedb(dir, "playlists.db", &mut data.report);
    for doc in &playlists {
        let id = str_field(doc, "_id").trim().to_owned();
        if id.is_empty() {
            continue;
        }
        let mut videos = Vec::new();
        if let Some(entries) = doc.get("videos").and_then(Value::as_array) {
            for entry in entries {
                let video_id = str_field(entry, "videoId").trim();
                if !crate::ytdlp::is_valid_video_id(video_id) {
                    continue;
                }
                videos.push(PlaylistVideo {
                    video_id: video_id.to_owned(),
                    title: str_field(entry, "title").to_owned(),
                    author: str_field(entry, "author").to_owned(),
                    author_id: str_field(entry, "authorId").to_owned(),
                    duration: entry.get("lengthSeconds").and_then(Value::as_f64),
                    time_added: entry.get("timeAdded").and_then(as_i64_ms).unwrap_or(0),
                });
            }
        }
        data.report.playlist_video_count += videos.len();
        data.playlists.push(Playlist {
            id,
            name: str_field(doc, "playlistName").trim().to_owned(),
            description: str_field(doc, "description").trim().to_owned(),
            protected: doc
                .get("protected")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            videos,
        });
    }
    data.report.playlist_count = data.playlists.len();

    // --- search-history.db -> search history -------------------------------
    // Shape: {_id: <query string>, lastUpdatedAt}
    let search_history = load_nedb(dir, "search-history.db", &mut data.report);
    for doc in &search_history {
        let query = str_field(doc, "_id").trim().to_owned();
        if query.is_empty() || query.chars().count() > 500 {
            continue;
        }
        data.search_history.push(SearchHistoryEntry {
            query,
            last_updated_at: doc.get("lastUpdatedAt").and_then(as_i64_ms).unwrap_or(0),
        });
    }
    data.search_history
        .sort_by_key(|e| std::cmp::Reverse(e.last_updated_at));
    data.report.search_history_count = data.search_history.len();

    // --- subscription-cache.db -> feed cache -------------------------------
    // Shape: {_id: <channelId>, videos: [{videoId, title, author, authorId,
    // viewCount, published (ms as string), lengthSeconds}], …}
    // Only `videos` is imported; shorts/liveStreams/community posts are
    // separate legacy surfaces with no native equivalent yet.
    let cache = load_nedb(dir, "subscription-cache.db", &mut data.report);
    for doc in &cache {
        let channel_id = str_field(doc, "_id").trim().to_owned();
        if !crate::ytdlp::is_valid_channel_id(&channel_id) {
            continue;
        }
        let Some(entries) = doc.get("videos").and_then(Value::as_array) else {
            continue;
        };
        let mut videos = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for entry in entries {
            let video_id = str_field(entry, "videoId").trim();
            if !crate::ytdlp::is_valid_video_id(video_id) || !seen.insert(video_id.to_owned()) {
                continue;
            }
            videos.push(FeedVideo {
                video_id: video_id.to_owned(),
                title: str_field(entry, "title").to_owned(),
                author: str_field(entry, "author").to_owned(),
                author_id: str_field(entry, "authorId").to_owned(),
                view_count: entry.get("viewCount").and_then(Value::as_u64),
                published: entry.get("published").and_then(as_i64_ms),
                duration: entry.get("lengthSeconds").and_then(Value::as_f64),
            });
        }
        data.report.feed_video_count += videos.len();
        if !videos.is_empty() {
            data.feed_cache.insert(channel_id, videos);
        }
    }

    // --- settings.db -> portable subset ------------------------------------
    // Docs are {_id: <settingName>, value}. Only keys with a native
    // equivalent port; `bounds` and Electron-era keys are skipped.
    let settings_docs = load_nedb(dir, "settings.db", &mut data.report);
    let mut by_key: std::collections::HashMap<String, &Value> = std::collections::HashMap::new();
    for doc in &settings_docs {
        by_key.insert(str_field(doc, "_id").to_owned(), doc);
    }
    if let Some(doc) = by_key.get("defaultQuality") {
        if let Some(quality) = doc.get("value").and_then(Value::as_str) {
            // "auto"/"" mean no usable cap; anything else numeric ports.
            data.settings_hint.max_height = quality.trim().parse::<u32>().ok().filter(|h| *h > 0);
        }
    }
    if let Some(doc) = by_key.get("defaultProfile") {
        if let Some(profile) = doc.get("value").and_then(Value::as_str) {
            let profile = profile.trim();
            if !profile.is_empty() {
                data.settings_hint.active_profile = Some(profile.to_owned());
            }
        }
    }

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
            std::env::temp_dir().join(format!("veytune-importer-test-{}-{n}", std::process::id()));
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
        // The profile itself is preserved with its (valid) memberships.
        assert_eq!(data.profiles.len(), 1);
        assert_eq!(data.profiles[0].channel_ids, ["UCaaaaaaaaaaaaaaaaaaaa"]);
        // Fixture only provides 2 of the 6 stores; the rest report missing.
        assert_eq!(data.report.missing_files.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_playlists_search_history_feed_and_settings() {
        let dir = fixture_dir(&[
            (
                "playlists.db",
                "{\"_id\":\"favorites\",\"playlistName\":\"Favorites\",\"description\":\"\",\"protected\":true,\"videos\":[\
                 {\"videoId\":\"dQw4w9WgXcQ\",\"title\":\"Song\",\"author\":\"Chan\",\"timeAdded\":1700000000000}]}",
            ),
            (
                "search-history.db",
                "{\"_id\":\"rust egui\",\"lastUpdatedAt\":{\"$$date\":1700000001000}}",
            ),
            (
                "subscription-cache.db",
                "{\"_id\":\"UCaaaaaaaaaaaaaaaaaaaa\",\"videos\":[\
                 {\"videoId\":\"abc123XYZ9-\",\"title\":\"New Vid\",\"author\":\"Chan A\",\"viewCount\":42,\"published\":\"1700000002000\",\"lengthSeconds\":60},\
                 {\"videoId\":\"bad/id\",\"title\":\"Evil\"}]}",
            ),
            (
                "settings.db",
                "{\"_id\":\"defaultQuality\",\"value\":\"720\"}\n{\"_id\":\"defaultProfile\",\"value\":\"allChannels\"}\n{\"_id\":\"bounds\",\"value\":{\"x\":1}}",
            ),
        ]);
        let data = import_from(&dir).unwrap();
        assert_eq!(data.playlists.len(), 1);
        assert_eq!(data.playlists[0].videos.len(), 1);
        assert_eq!(data.playlists[0].videos[0].time_added, 1_700_000_000_000);
        assert_eq!(data.search_history.len(), 1);
        assert_eq!(data.search_history[0].last_updated_at, 1_700_000_001_000);
        let feed = &data.feed_cache["UCaaaaaaaaaaaaaaaaaaaa"];
        assert_eq!(feed.len(), 1);
        assert_eq!(feed[0].published, Some(1_700_000_002_000));
        assert_eq!(data.report.feed_video_count, 1);
        assert_eq!(data.settings_hint.max_height, Some(720));
        assert_eq!(
            data.settings_hint.active_profile.as_deref(),
            Some("allChannels")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_files_are_reported_not_fatal() {
        let dir = fixture_dir(&[]);
        let data = import_from(&dir).unwrap();
        // profiles.db, history.db, playlists.db, search-history.db,
        // subscription-cache.db, settings.db
        assert_eq!(data.report.missing_files.len(), 6);
        assert_eq!(data.report.subscription_count, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
