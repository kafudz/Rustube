use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_directory: String,
}

impl Default for Settings {
    fn default() -> Self {
        let default_downloads = dirs::download_dir()
            .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("Downloads"));
        Self {
            download_directory: default_downloads.to_string_lossy().into_owned(),
        }
    }
}

fn settings_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("freetube-native")
        .join("settings.json")
}

pub fn load_settings() -> Settings {
    let path = settings_path();
    let Ok(contents) = fs::read(&path) else {
        return Settings::default();
    };
    serde_json::from_slice(&contents).unwrap_or_default()
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    let path = settings_path();
    let parent = path.parent().context("settings path has no parent directory")?;
    fs::create_dir_all(parent).context("could not create the settings directory")?;

    let serialized = serde_json::to_vec_pretty(settings).context("could not serialize settings")?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serialized).context("could not write temporary settings")?;

    // On Unix rename replaces the destination atomically. Windows does not
    // replace an existing file, so use a backup-and-restore fallback there.
    match fs::rename(&temporary, &path) {
        Ok(()) => Ok(()),
        Err(first_error) if path.exists() => {
            let backup = path.with_extension("json.bak");
            if backup.exists() {
                fs::remove_file(&backup).context("could not remove an old settings backup")?;
            }
            fs::rename(&path, &backup).context("could not back up existing settings")?;
            match fs::rename(&temporary, &path) {
                Ok(()) => {
                    let _ = fs::remove_file(backup);
                    Ok(())
                }
                Err(replace_error) => {
                    let _ = fs::rename(&backup, &path);
                    Err(replace_error).context(format!("could not replace settings after initial error: {first_error}"))
                }
            }
        }
        Err(error) => Err(error).context("could not atomically replace settings"),
    }
}
