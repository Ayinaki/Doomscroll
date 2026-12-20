use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Small user preferences kept beside the saved session.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    #[serde(default = "full_volume")]
    pub volume: f32,
}

fn full_volume() -> f32 {
    1.0
}

impl Default for Settings {
    fn default() -> Self {
        Self { volume: full_volume() }
    }
}

impl Settings {
    /// Keeps a hand-edited or corrupt file from setting NaN or an out-of-range level.
    fn sanitized(mut self) -> Self {
        if !self.volume.is_finite() {
            self.volume = full_volume();
        }
        self.volume = self.volume.clamp(0.0, 1.0);
        self
    }
}

/// `%APPDATA%\Doomscroll\settings.json` on Windows; falls back to the temp dir when APPDATA is unset.
pub fn settings_file_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Doomscroll").join("settings.json")
}

pub fn load_settings_from(path: &Path) -> Settings {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Settings>(&raw).ok())
        .unwrap_or_default()
        .sanitized()
}

pub fn save_settings_to(path: &Path, settings: &Settings) -> anyhow::Result<()> {
    let settings = settings.clone().sanitized();
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(&settings)?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes)?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

pub fn load_settings() -> Settings {
    load_settings_from(&settings_file_path())
}

pub fn save_settings(settings: &Settings) -> anyhow::Result<()> {
    save_settings_to(&settings_file_path(), settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join("doomscroll-settings-tests")
            .join(format!("{}-{name}.json", std::process::id()))
    }

    #[test]
    fn volume_round_trips_and_bad_values_are_clamped() {
        let path = temp_file("roundtrip");
        let _ = std::fs::remove_file(&path);
        assert_eq!(load_settings_from(&path).volume, 1.0, "missing file defaults to full");

        save_settings_to(&path, &Settings { volume: 0.42 }).unwrap();
        assert_eq!(load_settings_from(&path).volume, 0.42);

        std::fs::write(&path, r#"{"volume": 3.5}"#).unwrap();
        assert_eq!(load_settings_from(&path).volume, 1.0);
        std::fs::write(&path, r#"{"volume": -2}"#).unwrap();
        assert_eq!(load_settings_from(&path).volume, 0.0);
        std::fs::write(&path, r#"{"volume": "loud"}"#).unwrap();
        assert_eq!(load_settings_from(&path).volume, 1.0);

        // Out-of-range values are clamped on save too.
        save_settings_to(&path, &Settings { volume: 7.0 }).unwrap();
        assert_eq!(load_settings_from(&path).volume, 1.0);
        let _ = std::fs::remove_file(&path);
    }
}
