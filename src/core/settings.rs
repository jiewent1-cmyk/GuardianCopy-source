//! What the user chose last, and saved presets.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::layout::Rules;
use crate::core::safe_path::create_temporary;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preset {
    pub name: String,
    pub rules: Rules,
    pub project: String,
    /// Write an ASC MHL next to the copies.
    pub mhl: bool,
    pub targets: Vec<PathBuf>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub current: Preset,
    pub presets: Vec<Preset>,
}

pub fn load(path: &Path) -> std::io::Result<Settings> {
    match fs::read(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Settings::default()),
        content => Ok(serde_json::from_slice(&content?)?),
    }
}

pub fn save(path: &Path, settings: &Settings) -> std::io::Result<()> {
    write_whole(path, &serde_json::to_vec_pretty(settings)?)
}

/// The file has either its old or its new content, never half of it.
pub fn write_whole(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder)?;
    let (part, mut file) = create_temporary(folder)?;
    let written = file.write_all(content).and_then(|()| file.sync_all()).and_then(|()| fs::rename(&part, path));
    if written.is_err() {
        let _ = fs::remove_file(&part);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_come_back_and_broken_ones_are_an_error() {
        let dir = std::env::temp_dir().join(format!("guardiancopy_settings_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");
        assert_eq!(load(&path).unwrap(), Settings::default());
        let preset = Preset { name: "婚礼".into(), mhl: true, ..Default::default() };
        let settings = Settings { current: preset.clone(), presets: vec![preset] };
        save(&path, &settings).unwrap();
        assert_eq!(load(&path).unwrap(), settings);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::write(&path, b"{").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn a_planted_link_is_replaced_and_not_followed() {
        let dir = std::env::temp_dir().join(format!("guardiancopy_planted_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim");
        fs::write(&victim, b"precious").unwrap();
        for name in ["r.txt", "r.txt.new"] {
            std::os::unix::fs::symlink(&victim, dir.join(name)).unwrap();
        }
        write_whole(&dir.join("r.txt"), b"report").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"precious");
        assert_eq!(fs::read(dir.join("r.txt")).unwrap(), b"report");
        assert!(!dir.join("r.txt").is_symlink());
    }
}
