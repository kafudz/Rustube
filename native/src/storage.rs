use crate::model::{Channel, HistoryEntry};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_directory: String,
    /// Schema version of this file. Bump when fields are removed/renamed;
    /// additive fields rely on `#[serde(default)]`.
    pub schema_version: u32,
    /// Preferred maximum video height for the yt-dlp format selector.
    /// `0` = no cap. Default 1080: an untuned `bv*+ba/b` happily selects an
    /// 8K/AV1 stream that Intel iGPUs without AV1 decode (pre-Alder Lake)
    /// fall back to software decoding for — several hundred % CPU.
    pub max_height: u32,
}

fn default_max_height() -> u32 {
    1080
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_directory: default_download_dir(),
            schema_version: 1,
            max_height: default_max_height(),
        }
    }
}

fn default_download_dir() -> String {
    dirs::download_dir()
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("Downloads")
        })
        .to_string_lossy()
        .into_owned()
}

fn config_subdir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
        .join("freetube-native")
}

fn settings_path() -> PathBuf {
    config_subdir().join("settings.json")
}

pub fn library_path() -> PathBuf {
    config_subdir().join("library.json")
}

/// Native replacement for the legacy `profiles.db` subscriptions +
/// `history.db` record sets. Versioned so a future split (e.g. rusqlite)
/// can migrate from it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryState {
    pub schema_version: u32,
    pub subscriptions: Vec<Channel>,
    pub history: Vec<HistoryEntry>,
}

impl LibraryState {
    /// Merge imported records, de-duplicating by channel/video ID.
    /// Returns `(new_subscriptions, new_history_entries)`.
    pub fn merge(&mut self, channels: Vec<Channel>, history: Vec<HistoryEntry>) -> (usize, usize) {
        let mut added_channels = 0;
        for channel in channels {
            if !self.subscriptions.iter().any(|c| c.id == channel.id) {
                self.subscriptions.push(channel);
                added_channels += 1;
            }
        }
        let mut added_history = 0;
        for entry in history {
            if !self.history.iter().any(|h| h.video_id == entry.video_id) {
                self.history.push(entry);
                added_history += 1;
            }
        }
        self.schema_version = 1;
        (added_channels, added_history)
    }
}

pub fn load_library() -> LibraryState {
    load_json_or_default(&library_path())
}

pub fn save_library(library: &LibraryState) -> Result<()> {
    save_json_atomic(&library_path(), library)
}

pub fn load_settings() -> Settings {
    let path = settings_path();
    let Ok(contents) = fs::read(&path) else {
        return Settings::default();
    };
    match serde_json::from_slice(&contents) {
        Ok(settings) => settings,
        Err(error) => {
            // Never silently discard a corrupt settings file: keep it for
            // manual recovery and tell the user on stderr (egui has no log
            // pane yet).
            let backup = path.with_extension("json.corrupt.bak");
            if let Err(e) = fs::copy(&path, &backup) {
                eprintln!("freetube-native: corrupt settings ({error}); backup copy failed: {e}");
            } else {
                eprintln!(
                    "freetube-native: corrupt settings ({error}); backed up to {} and using defaults",
                    backup.display()
                );
            }
            Settings::default()
        }
    }
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    save_json_atomic(&settings_path(), settings)
}

fn load_json_or_default<T>(path: &std::path::Path) -> T
where
    T: serde::de::DeserializeOwned + Default,
{
    let Ok(contents) = fs::read(path) else {
        return T::default();
    };
    serde_json::from_slice(&contents).unwrap_or_else(|error| {
        eprintln!(
            "freetube-native: corrupt {} ({error}); using empty state",
            path.display()
        );
        T::default()
    })
}

/// Atomic JSON write: serialize to a temp file in the same directory, fsync,
/// then rename over the destination (atomic on POSIX; backup-and-restore
/// fallback on Windows where rename cannot replace).
fn save_json_atomic<T: Serialize>(path: &std::path::Path, value: &T) -> Result<()> {
    let parent = path.parent().context("path has no parent directory")?;
    fs::create_dir_all(parent).context("could not create the config directory")?;

    let serialized = serde_json::to_vec_pretty(value).context("could not serialize")?;
    let temporary = path.with_extension("json.tmp");
    {
        let mut file = fs::File::create(&temporary).context("could not write temporary file")?;
        file.write_all(&serialized)
            .context("could not write temporary file")?;
        // Flush to stable storage before rename so a crash/power loss cannot
        // leave a zero-length file at the destination.
        file.sync_all().context("could not sync temporary file")?;
    }

    match fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(first_error) if path.exists() => {
            let backup = path.with_extension("json.bak");
            if backup.exists() {
                fs::remove_file(&backup).context("could not remove an old backup")?;
            }
            fs::rename(path, &backup).context("could not back up existing file")?;
            match fs::rename(&temporary, path) {
                Ok(()) => {
                    let _ = fs::remove_file(backup);
                    Ok(())
                }
                Err(replace_error) => {
                    let _ = fs::rename(&backup, path);
                    Err(replace_error).context(format!(
                        "could not replace file after initial error: {first_error}"
                    ))
                }
            }
        }
        Err(error) => Err(error).context("could not atomically replace file"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_json_without_new_fields_uses_defaults() {
        let old = r#"{"download_directory":"/tmp/dl"}"#;
        let settings: Settings = serde_json::from_slice(old.as_bytes()).unwrap();
        assert_eq!(settings.download_directory, "/tmp/dl");
        assert_eq!(settings.max_height, default_max_height());
        // schema_version comes from `#[serde(default)]` on the struct, i.e. 0
        // for a pre-versioning file — acceptable sentinel for "legacy".
    }

    #[test]
    fn merge_deduplicates_by_id() {
        let mut library = LibraryState::default();
        let channel = Channel {
            id: "UC1".into(),
            name: "A".into(),
            thumbnail: None,
        };
        let entry = HistoryEntry {
            video_id: "v1".into(),
            ..Default::default()
        };
        assert_eq!(
            library.merge(vec![channel.clone()], vec![entry.clone()]),
            (1, 1)
        );
        assert_eq!(library.merge(vec![channel], vec![entry]), (0, 0));
        assert_eq!(library.schema_version, 1);
    }
}
