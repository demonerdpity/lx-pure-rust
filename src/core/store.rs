use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use super::models::{AudioQuality, PlayMode, PlaylistRecord, Track};

const MAX_RECENT: usize = 200;

/// Resolves the data directory once, migrating a pre-rename install in place.
/// Under `cfg(test)`, uses an isolated temp directory so unit tests never touch real user data.
pub fn data_root() -> PathBuf {
    static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();
    DATA_ROOT
        .get_or_init(|| {
            if cfg!(test) {
                return std::env::temp_dir()
                    .join(format!("sona_test_data_{}", std::process::id()));
            }
            let local = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
            resolve_data_root(&local)
        })
        .clone()
}

/// Returns `<local>/Sona/v1`, moving `<local>/LXPureDeskData/rust-v1` when possible.
/// Any migration failure falls back to the legacy directory so data is never lost.
fn resolve_data_root(local: &Path) -> PathBuf {
    let new_root = local.join("Sona").join("v1");
    if new_root.exists() {
        return new_root;
    }
    let legacy_root = local.join("LXPureDeskData").join("rust-v1");
    if !legacy_root.exists() {
        return new_root;
    }
    if let Err(err) = std::fs::create_dir_all(local.join("Sona")) {
        tracing::warn!(
            "failed to create {}: {err}; keeping legacy data dir {}",
            local.join("Sona").display(),
            legacy_root.display()
        );
        return legacy_root;
    }
    match std::fs::rename(&legacy_root, &new_root) {
        Ok(()) => new_root,
        Err(err) => {
            tracing::warn!(
                "failed to migrate {} to {}: {err}; keeping legacy data dir",
                legacy_root.display(),
                new_root.display()
            );
            legacy_root
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryData {
    pub local_folders: Vec<String>,
    pub local_tracks: Vec<Track>,
    pub favorites: Vec<Track>,
    pub playlists: Vec<PlaylistRecord>,
    pub recent: Vec<Track>,
    pub volume: f32,
    pub play_mode: PlayMode,
    pub preferred_quality: AudioQuality,
    pub is_dark: bool,
    pub accent_preset: String,
    pub fluid_ambient_bg: bool,
    pub show_translation_lyrics: bool,
    pub auto_fallback_source: bool,
    pub close_to_tray: bool,
    pub disable_auto_play_on_launch: bool,
    pub lyric_font_scale: u8,
    pub lyric_align_center: bool,
    pub lyric_offsets_ms: HashMap<String, i64>,
    pub desktop_lyrics_enabled: bool,
    pub desktop_lyrics_locked: bool,
    pub desktop_lyrics_pos: Option<(i32, i32)>,
    pub desktop_lyrics_font_size: u32,
}

impl Default for LibraryData {
    fn default() -> Self {
        Self {
            local_folders: Vec::new(),
            local_tracks: Vec::new(),
            favorites: Vec::new(),
            playlists: Vec::new(),
            recent: Vec::new(),
            volume: 0.80,
            play_mode: PlayMode::ListLoop,
            preferred_quality: AudioQuality::Q320k,
            is_dark: true,
            accent_preset: "dynamic".to_string(),
            fluid_ambient_bg: true,
            show_translation_lyrics: true,
            auto_fallback_source: true,
            close_to_tray: true,
            disable_auto_play_on_launch: true,
            lyric_font_scale: 1,
            lyric_align_center: false,
            lyric_offsets_ms: HashMap::new(),
            desktop_lyrics_enabled: false,
            desktop_lyrics_locked: false,
            desktop_lyrics_pos: None,
            desktop_lyrics_font_size: 28,
        }
    }
}

impl LibraryData {
    pub fn is_favorite(&self, track_id: &str) -> bool {
        self.favorites.iter().any(|track| track.id == track_id)
    }

    /// Toggles the track in favorites; returns whether it is favorited afterwards.
    pub fn toggle_favorite(&mut self, track: &Track) -> bool {
        if let Some(pos) = self.favorites.iter().position(|t| t.id == track.id) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.push(track.clone());
            true
        }
    }

    /// Moves the track to the front of recent history, deduplicated by id and capped.
    pub fn record_recent(&mut self, track: &Track) {
        self.recent.retain(|t| t.id != track.id);
        self.recent.insert(0, track.clone());
        self.recent.truncate(MAX_RECENT);
    }

    pub fn create_playlist(&mut self, name: &str) -> String {
        let name = name.trim();
        let id = format!("pl:{:x}{:08x}", now_ms(), rand::random::<u32>());
        self.playlists.push(PlaylistRecord {
            id: id.clone(),
            name: if name.is_empty() { "新建歌单".to_string() } else { name.to_string() },
            created_at_ms: now_ms(),
            tracks: Vec::new(),
        });
        id
    }

    pub fn delete_playlist(&mut self, playlist_id: &str) {
        self.playlists.retain(|p| p.id != playlist_id);
    }

    pub fn rename_playlist(&mut self, playlist_id: &str, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(pl) = self.playlists.iter_mut().find(|p| p.id == playlist_id) {
            pl.name = trimmed.to_string();
            true
        } else {
            false
        }
    }

    /// Adds the track if the playlist exists and does not already contain it.
    pub fn add_track_to_playlist(&mut self, playlist_id: &str, track: &Track) -> bool {
        let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == playlist_id) else {
            return false;
        };
        if playlist.tracks.iter().any(|t| t.id == track.id) {
            return false;
        }
        playlist.tracks.push(track.clone());
        true
    }

    pub fn remove_track_from_playlist(&mut self, playlist_id: &str, track_id: &str) {
        if let Some(playlist) = self.playlists.iter_mut().find(|p| p.id == playlist_id) {
            playlist.tracks.retain(|t| t.id != track_id);
        }
    }

    /// Adds a local folder path, deduplicated case-insensitively.
    pub fn add_local_folder(&mut self, folder: String) -> bool {
        let folder = folder.trim().to_string();
        if folder.is_empty() {
            return false;
        }
        let lower = folder.to_lowercase();
        if self.local_folders.iter().any(|f| f.to_lowercase() == lower) {
            return false;
        }
        self.local_folders.push(folder);
        true
    }
}

pub struct LibraryStore {
    root_dir: PathBuf,
}

impl LibraryStore {
    pub fn default_store() -> Self {
        Self::new(data_root())
    }

    pub fn new(root_dir: PathBuf) -> Self {
        Self { root_dir }
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.root_dir.join("covers")
    }

    pub fn load(&self) -> LibraryData {
        let path = self.root_dir.join("library.json");
        std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<LibraryData>(&bytes).ok())
            .unwrap_or_default()
    }

    /// Atomically writes `library.json` via a temp file + rename.
    pub fn save(&self, data: &LibraryData) -> Result<()> {
        std::fs::create_dir_all(&self.root_dir)
            .with_context(|| format!("create data dir {}", self.root_dir.display()))?;
        let path = self.root_dir.join("library.json");
        let tmp_path = self.root_dir.join("library.json.tmp");
        let json = serde_json::to_vec_pretty(data).context("serialize library data")?;
        std::fs::write(&tmp_path, json)
            .with_context(|| format!("write {}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, &path)
            .with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::MusicSource;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_store_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn track(id: &str) -> Track {
        Track {
            id: id.to_string(),
            title: format!("Title {id}"),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            source: MusicSource::Local,
            duration_ms: 180_000,
            local_path: Some(format!("D:/music/{id}.wav")),
            cover_path: None,
            format_badge: Some("WAV".to_string()),
            ..Track::default()
        }
    }

    #[test]
    fn save_and_reload_round_trip_atomically() {
        let dir = temp_dir("roundtrip");
        let store = LibraryStore::new(dir.join("root"));

        let initial = store.load();
        assert_eq!(initial.volume, 0.80);
        assert!(initial.is_dark);
        assert_eq!(initial.play_mode, PlayMode::ListLoop);
        assert!(initial.local_tracks.is_empty());

        let mut data = initial;
        data.local_tracks.push(track("a"));
        data.favorites.push(track("a"));
        data.volume = 0.42;
        data.is_dark = false;
        data.play_mode = PlayMode::Shuffle;
        data.add_local_folder("D:\\Music".to_string());
        store.save(&data).unwrap();

        assert!(dir.join("root").join("library.json").is_file());
        assert!(!dir.join("root").join("library.json.tmp").exists());

        let loaded = store.load();
        assert_eq!(loaded.local_tracks, data.local_tracks);
        assert_eq!(loaded.favorites, data.favorites);
        assert_eq!(loaded.volume, 0.42);
        assert!(!loaded.is_dark);
        assert_eq!(loaded.play_mode, PlayMode::Shuffle);
        assert_eq!(loaded.local_folders, vec!["D:\\Music".to_string()]);

        // Corrupt file falls back cleanly to defaults.
        std::fs::write(dir.join("root").join("library.json"), b"{not valid json").unwrap();
        let fallback = store.load();
        assert_eq!(fallback.volume, 0.80);
        assert!(fallback.local_tracks.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn favorite_toggle_switches_membership() {
        let mut data = LibraryData::default();
        let t = track("fav");
        assert!(!data.is_favorite("fav"));
        assert!(data.toggle_favorite(&t));
        assert!(data.is_favorite("fav"));
        assert_eq!(data.favorites.len(), 1);
        assert!(!data.toggle_favorite(&t));
        assert!(!data.is_favorite("fav"));
        assert!(data.favorites.is_empty());
    }

    #[test]
    fn recent_dedups_and_caps_at_200() {
        let mut data = LibraryData::default();
        for i in 0..205 {
            data.record_recent(&track(&format!("t{i}")));
        }
        assert_eq!(data.recent.len(), 200);
        assert_eq!(data.recent[0].id, "t204");
        assert!(data.recent.iter().all(|t| t.id != "t0"));

        data.record_recent(&track("t100"));
        assert_eq!(data.recent.len(), 200);
        assert_eq!(data.recent[0].id, "t100");
        assert_eq!(data.recent.iter().filter(|t| t.id == "t100").count(), 1);
    }

    #[test]
    fn playlist_crud_works() {
        let mut data = LibraryData::default();
        let id = data.create_playlist("  Night Drive  ");
        assert_eq!(data.playlists.len(), 1);
        assert_eq!(data.playlists[0].id, id);
        assert_eq!(data.playlists[0].name, "Night Drive");
        assert!(data.playlists[0].created_at_ms > 0);

        let a = track("a");
        let b = track("b");
        assert!(data.add_track_to_playlist(&id, &a));
        assert!(!data.add_track_to_playlist(&id, &a));
        assert!(data.add_track_to_playlist(&id, &b));
        assert!(!data.add_track_to_playlist("missing", &a));
        assert_eq!(data.playlists[0].tracks.len(), 2);

        data.remove_track_from_playlist(&id, "a");
        assert_eq!(data.playlists[0].tracks.len(), 1);
        assert_eq!(data.playlists[0].tracks[0].id, "b");

        data.delete_playlist(&id);
        assert!(data.playlists.is_empty());

        assert_eq!(data.create_playlist("   ").is_empty(), false);
        assert_eq!(data.playlists[0].name, "新建歌单");
    }

    #[test]
    fn data_root_uses_new_path_for_fresh_install() {
        let base = temp_dir("data_root_fresh");
        assert_eq!(resolve_data_root(&base), base.join("Sona").join("v1"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn data_root_migrates_legacy_dir_preserving_files() {
        let base = temp_dir("data_root_migrate");
        let legacy = base.join("LXPureDeskData").join("rust-v1");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("library.json"), b"{\"volume\":0.42}").unwrap();

        let migrated = resolve_data_root(&base);
        assert_eq!(migrated, base.join("Sona").join("v1"));
        assert_eq!(
            std::fs::read(migrated.join("library.json")).unwrap(),
            b"{\"volume\":0.42}"
        );
        assert!(!legacy.exists());

        // An existing new root always wins, even if a legacy dir reappears.
        std::fs::create_dir_all(&legacy).unwrap();
        assert_eq!(resolve_data_root(&base), migrated);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn local_folder_dedup_is_case_insensitive() {
        let mut data = LibraryData::default();
        assert!(data.add_local_folder("D:\\Music".to_string()));
        assert!(!data.add_local_folder("d:\\music".to_string()));
        assert!(data.add_local_folder("D:\\Other".to_string()));
        assert!(!data.add_local_folder("   ".to_string()));
        assert_eq!(data.local_folders.len(), 2);
    }
}
