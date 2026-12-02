use crate::error::{AppError, AppResult};
use crate::persistence;
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundConfig {
    keep_alive: bool,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct ClosePreference {
    pub keep_alive: bool,
    pub tray_available: bool,
}

pub fn read(dir: &Path, tray_available: bool) -> ClosePreference {
    let config: BackgroundConfig = fs::read(dir.join("background.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    ClosePreference {
        keep_alive: tray_available && config.keep_alive,
        tray_available,
    }
}

pub fn save(dir: &Path, keep_alive: bool, tray_available: bool) -> AppResult<ClosePreference> {
    if keep_alive && !tray_available {
        return Err(AppError::msg("系统托盘不可用，无法最小化到托盘。"));
    }
    let _guard = persistence::lock(dir)?;
    persistence::write_json(&dir.join("background.json"), &BackgroundConfig { keep_alive })?;
    Ok(ClosePreference { keep_alive, tray_available })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_preferences_defaults_and_tray_availability() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("background.json");
        assert!(!read(&dir, true).keep_alive);
        for input in ["{}", "{", r#"{"keepAlive":"true"}"#, r#"{"keepAlive":false}"#] {
            fs::write(&path, input).unwrap();
            assert!(!read(&dir, true).keep_alive);
        }
        fs::write(&path, "{ \"keepAlive\" :\n true }").unwrap();
        assert!(read(&dir, true).keep_alive);
        assert!(!read(&dir, false).keep_alive);
        assert!(save(&dir, true, false).is_err());
        assert!(read(&dir, true).keep_alive);
        save(&dir, false, true).unwrap();
        assert!(!read(&dir, true).keep_alive);
        save(&dir, true, true).unwrap();
        assert!(read(&dir, true).keep_alive);
        // A backup that cannot be replaced makes the save fail before publication.
        let backup = dir.join("background.json.bak");
        fs::remove_file(&backup).unwrap();
        fs::create_dir(&backup).unwrap();
        assert!(save(&dir, false, true).is_err());
        assert!(read(&dir, true).keep_alive);
        fs::remove_dir_all(dir).unwrap();
    }
}
