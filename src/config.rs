//! Settings model and its on-disk form.

use crate::geometry::Fit;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

/// A config larger than this was not written by us.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LIBRARY: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    /// GIF and WebP, decoded frame by frame.
    Animation,
    Photo,
}

pub const VIDEO_EXT: &[&str] = &["mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv"];
pub const ANIMATION_EXT: &[&str] = &["gif", "webp"];
pub const PHOTO_EXT: &[&str] = &["jpg", "jpeg", "png", "bmp"];

pub fn media_kind(path: &Path) -> Option<MediaKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let has = |list: &[&str]| list.contains(&ext.as_str());
    if has(VIDEO_EXT) {
        Some(MediaKind::Video)
    } else if has(ANIMATION_EXT) {
        Some(MediaKind::Animation)
    } else if has(PHOTO_EXT) {
        Some(MediaKind::Photo)
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    pub path: PathBuf,
    #[serde(default)]
    pub fit: Fit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Keyed by the monitor's stable device id.
    pub monitors: BTreeMap<String, Assignment>,
    pub library: Vec<PathBuf>,
    pub pause_when_covered: bool,
    pub pause_on_battery: bool,
    pub limit_30fps: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            monitors: BTreeMap::new(),
            library: Vec::new(),
            pause_when_covered: true,
            pause_on_battery: true,
            limit_30fps: false,
        }
    }
}

impl Config {
    /// Adds a file to the front of the library, or moves it there.
    pub fn remember(&mut self, path: PathBuf) {
        self.library.retain(|p| *p != path);
        self.library.insert(0, path);
        self.library.truncate(MAX_LIBRARY);
    }

    /// Never fails: a damaged file is set aside and defaults are used.
    pub fn load(dir: &Path) -> Self {
        let file = dir.join("config.json");
        match read_limited(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                let _ = fs::rename(&file, dir.join("config.broken.json"));
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Writes to a sibling file first, so a crash cannot leave half a config.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let tmp = dir.join("config.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, dir.join("config.json"))
    }
}

fn read_limited(file: &Path) -> io::Result<Vec<u8>> {
    if fs::metadata(file)?.len() > MAX_CONFIG_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    fs::read(file)
}

/// `%APPDATA%\UMTwallpaper`, or `UMT_DATA_DIR` for tests and portable use.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = env::var_os("UMT_DATA_DIR") {
        return dir.into();
    }
    env::var_os("APPDATA").map_or_else(env::temp_dir, PathBuf::from).join("UMTwallpaper")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("umt-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn kinds_ignore_case_and_reject_unknown() {
        assert_eq!(media_kind(Path::new("a.MP4")), Some(MediaKind::Video));
        assert_eq!(media_kind(Path::new("a.Gif")), Some(MediaKind::Animation));
        assert_eq!(media_kind(Path::new("a.jpeg")), Some(MediaKind::Photo));
        assert_eq!(media_kind(Path::new("a.exe")), None);
        assert_eq!(media_kind(Path::new("mp4")), None);
    }

    #[test]
    fn round_trips_unicode_paths() {
        let dir = temp("roundtrip");
        let mut c = Config::default();
        c.remember(r"C:\Görseller\şelale 🌊.mp4".into());
        c.monitors
            .insert(r"\\?\DISPLAY#X".into(), Assignment { path: c.library[0].clone(), fit: Fit::Contain });
        c.save(&dir).unwrap();
        c.save(&dir).unwrap();
        assert_eq!(Config::load(&dir), c);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn damaged_config_is_kept_aside() {
        let dir = temp("damaged");
        fs::write(dir.join("config.json"), "{ not json").unwrap();
        assert_eq!(Config::load(&dir), Config::default());
        assert!(dir.join("config.broken.json").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_fields_get_defaults() {
        let c: Config = serde_json::from_str(r#"{"limit_30fps":true}"#).unwrap();
        assert!(c.limit_30fps && c.pause_when_covered);
    }

    #[test]
    fn remember_moves_to_front_without_duplicates() {
        let mut c = Config::default();
        for p in ["a.mp4", "b.mp4", "a.mp4"] {
            c.remember(p.into());
        }
        assert_eq!(c.library, [PathBuf::from("a.mp4"), "b.mp4".into()]);
    }
}
