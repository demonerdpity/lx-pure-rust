// Karaoke models, local persistence, YIN pitch v4 extractor, scorer, mid-side DSP & WAV mixer.

#![allow(dead_code)]

use anyhow::{Context, Result, bail, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use super::store::data_root;

const SAMPLE_RATE: u32 = 44_100;
const PITCH_HOP_MS: u32 = 20;
const PITCH_FRAME_SIZE: usize = 2048;
const CREPE_SAMPLE_RATE: u32 = 16_000;
const PCM_CHUNK_FRAMES: usize = 4096;
const STEREO_F32_BYTES_PER_FRAME: usize = 8;
const MONO_F32_BYTES_PER_FRAME: usize = 4;
const WAV_HEADER_BYTES: usize = 44;

static PLAYLIST_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KaraokeMode {
    LocalFast,
    AiFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KaraokePymssModel {
    #[serde(
        rename = "BS_ROFORMER_HYPERACE_V2",
        alias = "BsRoformerHyperAceV2",
        alias = "bs_roformer_voc_hyperacev2"
    )]
    BsRoformerHyperAceV2,
    #[serde(
        rename = "DUALITY_KARA2",
        alias = "DualityKara2",
        alias = "mel_band_roformer_duality_kara2_student"
    )]
    DualityKara2,
}

impl KaraokePymssModel {
    pub fn catalog_name(self) -> &'static str {
        match self {
            Self::BsRoformerHyperAceV2 => "bs_roformer_voc_hyperacev2",
            Self::DualityKara2 => "mel_band_roformer_duality_kara2_student",
        }
    }

    pub fn mode(self) -> &'static str {
        match self {
            Self::BsRoformerHyperAceV2 => "standard_2stem",
            Self::DualityKara2 => "kara2_keep_backing",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::BsRoformerHyperAceV2 => "BS-RoFormer HyperACE v2（去全部人声）",
            Self::DualityKara2 => "Duality Kara2（留和声去主唱）",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::BsRoformerHyperAceV2 => "HyperACE v2",
            Self::DualityKara2 => "Duality Kara2",
        }
    }

    pub fn keeps_backing_vocals(self) -> bool {
        matches!(self, Self::DualityKara2)
    }

    pub fn from_str_or_default(raw: impl AsRef<str>) -> Self {
        let normalized: String = raw
            .as_ref()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        match normalized.as_str() {
            "dualitykara2" | "melbandroformerdualitykara2student" => Self::DualityKara2,
            _ => Self::BsRoformerHyperAceV2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(i32)]
pub enum MonitorPreset {
    #[default]
    Dry = 0,
    Ktv = 1,
    Studio = 2,
    Hall = 3,
}

impl MonitorPreset {
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::Ktv,
            2 => Self::Studio,
            3 => Self::Hall,
            _ => Self::Dry,
        }
    }

    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Dry => "干声",
            Self::Ktv => "KTV",
            Self::Studio => "录音棚",
            Self::Hall => "演唱会",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ReverbPreset {
    #[default]
    #[serde(rename = "ORIGINAL", alias = "Original")]
    Original,
    #[serde(rename = "KTV", alias = "Ktv")]
    Ktv,
    #[serde(rename = "STUDIO", alias = "Studio")]
    Studio,
    #[serde(rename = "CONCERT", alias = "Concert")]
    Concert,
}

impl ReverbPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "原声",
            Self::Ktv => "KTV",
            Self::Studio => "录音棚",
            Self::Concert => "演唱会",
        }
    }

    pub fn room_size(self) -> f32 {
        match self {
            Self::Original => 0.0,
            Self::Ktv => 0.55,
            Self::Studio => 0.35,
            Self::Concert => 0.82,
        }
    }

    pub fn damping(self) -> f32 {
        match self {
            Self::Original => 0.5,
            Self::Ktv => 0.45,
            Self::Studio => 0.65,
            Self::Concert => 0.30,
        }
    }

    pub fn wet(self) -> f32 {
        match self {
            Self::Original => 0.0,
            Self::Ktv => 0.28,
            Self::Studio => 0.16,
            Self::Concert => 0.40,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct KaraokeServerConfig {
    pub server_url: String,
    pub api_token: String,
    pub use_local_ai_compute: bool,
    pub cloud_ai_explicit: bool,
    pub auto_upload_local_stems: bool,
    pub use_pymss_gpu: bool,
    pub pymss_model: String,
    pub monitor_enabled: bool,
    pub monitor_gain: f32,
    pub monitor_preset: i32,
    pub singing_acc_gain: f32,
}

impl Default for KaraokeServerConfig {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            api_token: String::new(),
            use_local_ai_compute: true,
            cloud_ai_explicit: false,
            auto_upload_local_stems: false,
            use_pymss_gpu: true,
            pymss_model: "BS_ROFORMER_HYPERACE_V2".to_string(),
            monitor_enabled: false,
            monitor_gain: 0.75,
            monitor_preset: 0,
            singing_acc_gain: 0.80,
        }
    }
}

pub(crate) fn retry_sharing<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for delay in [10, 25, 50, 100, 200] {
        match op() {
            Err(e) if e.raw_os_error() == Some(32) => std::thread::sleep(std::time::Duration::from_millis(delay)),
            result => return result,
        }
    }
    op()
}

impl KaraokeServerConfig {
    pub fn is_configured(&self) -> bool {
        !self.server_url.trim().is_empty() && !self.api_token.trim().is_empty()
    }

    pub fn cloud_allowed(&self) -> bool {
        self.cloud_ai_explicit && !self.use_local_ai_compute && self.is_configured()
    }

    pub fn is_karaoke_ready(&self) -> bool {
        self.cloud_allowed() || self.use_local_ai_compute
    }

    pub fn resolved_pymss_model(&self) -> KaraokePymssModel {
        KaraokePymssModel::from_str_or_default(&self.pymss_model)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PitchBar {
    pub start_ms: u64,
    pub end_ms: u64,
    pub midi: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PitchTrack {
    pub version: i32,
    pub sample_rate: u32,
    pub hop_ms: u32,
    pub bars: Vec<PitchBar>,
}

impl Default for PitchTrack {
    fn default() -> Self {
        Self { version: 1, sample_rate: SAMPLE_RATE, hop_ms: PITCH_HOP_MS, bars: Vec::new() }
    }
}

fn deserialize_flexible_bool<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Bool(flag) => flag,
        serde_json::Value::Number(number) => number
            .as_i64()
            .map(|v| v != 0)
            .or_else(|| number.as_f64().map(|v| v != 0.0))
            .unwrap_or(false),
        serde_json::Value::String(text) => {
            matches!(text.trim().to_ascii_lowercase().as_str(), "true" | "1")
        }
        _ => false,
    })
}

fn default_device_os() -> String {
    "windows".to_string()
}

fn default_track_json() -> String {
    "{}".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KaraokeRecord {
    pub record_id: String,
    pub song_key: String,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: String,
    pub total_score: f32,
    pub pitch_score: f32,
    pub rhythm_score: f32,
    pub grade: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub device_name: String,
    #[serde(default = "default_device_os")]
    pub device_os: String,
    pub sung_at: u64,
    pub updated_at: u64,
    #[serde(default, deserialize_with = "deserialize_flexible_bool")]
    pub deleted: bool,
    #[serde(default)]
    pub local_audio_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencyProfile {
    pub profile_key: String,
    pub device_os: String,
    pub device_name: String,
    pub transport: String,
    pub latency_ms: i32,
    pub calibrated_by: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KaraokePlaylistItem {
    pub song_key: String,
    pub stem_key: String,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub cover_url: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default = "default_track_json")]
    pub track_json: String,
    #[serde(default)]
    pub added_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default, deserialize_with = "deserialize_flexible_bool")]
    pub deleted: bool,
    #[serde(default, deserialize_with = "deserialize_flexible_bool")]
    pub stem_ready: bool,
}

impl Default for KaraokePlaylistItem {
    fn default() -> Self {
        Self {
            song_key: String::new(),
            stem_key: String::new(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            cover_url: String::new(),
            duration_ms: 0,
            track_json: default_track_json(),
            added_at: 0,
            updated_at: 0,
            deleted: false,
            stem_ready: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum KaraokeQueueItemStatus {
    #[default]
    Pending,
    Queued,
    Preparing,
    ReadyLocal,
    ReadyCloud,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KaraokeQueueProgress {
    pub status: KaraokeQueueItemStatus,
    pub progress: f32,
    pub detail: String,
}

impl Default for KaraokeQueueProgress {
    fn default() -> Self {
        Self { status: KaraokeQueueItemStatus::Pending, progress: 0.0, detail: String::new() }
    }
}

// ---------------------------------------------------------------------------
// Key & UI helpers
// ---------------------------------------------------------------------------

fn normalize_text(input: &str) -> String {
    input
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !"'.,，&\"、()（）`~-<>|/[]!！·".contains(*c))
        .collect()
}

fn artist_tokens(artist: &str) -> Vec<String> {
    artist
        .split(|c: char| matches!(c, '/' | '、' | ',' | '，' | '&'))
        .map(normalize_text)
        .filter(|token| !token.is_empty() && token != "未知歌手" && token != "unknown")
        .collect()
}

/// Cross-platform stable song key (16-char lowercase hex FNV-1a of normalized title + primary artist).
pub fn karaoke_song_key(title: &str, artist: &str) -> String {
    let primary_artist = artist_tokens(artist)
        .into_iter()
        .next()
        .unwrap_or_else(|| normalize_text(artist));
    let input = format!("{}|{}", normalize_text(title), primary_artist);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 2-second duration bucket keeps studio and live versions from sharing stems.
pub fn karaoke_stem_key(song_key: &str, duration_ms: u64) -> String {
    let bucket_seconds = ((duration_ms / 1000 + 1) / 2) * 2;
    format!("{song_key}_{bucket_seconds}")
}

pub fn karaoke_grade(score: f32) -> &'static str {
    if score >= 92.0 {
        "SSS"
    } else if score >= 85.0 {
        "SS"
    } else if score >= 75.0 {
        "S"
    } else if score >= 60.0 {
        "A"
    } else {
        "B"
    }
}

pub fn is_bluetooth_output(name: &str) -> bool {
    let lower = name.to_lowercase();
    [
        "bluetooth",
        "airpods",
        "buds",
        "tws",
        "hands-free",
        "a2dp",
        "wh-1000",
        "wf-1000",
        "蓝牙",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Heuristic detection of loudspeaker / monitor outputs where enabling live microphone
/// ear-monitor risks an acoustic feedback howling loop with a desktop or laptop mic.
pub fn is_likely_speaker_output(name: &str) -> bool {
    let lower = name.to_lowercase();
    let explicitly_headphone = ["headphone", "headset", "earphone", "earbud", "耳机", "耳麦"]
        .iter()
        .any(|m| lower.contains(m));
    if explicitly_headphone {
        return false;
    }
    [
        "speaker",
        "扬声器",
        "音箱",
        "漫步者",
        "edifier",
        "soundbar",
        "hdmi",
        "display audio",
        "nvidia high definition audio",
        "amd high definition audio",
        "intel(r) display audio",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Slider position (0..=6) -> monitor gain (0..=24), piecewise 0..2 / 2..4 / 4..6.
pub fn monitor_slider_to_gain(position: f32) -> f32 {
    if position <= 2.0 {
        position
    } else if position <= 4.0 {
        2.0 + (position - 2.0) * 3.0
    } else {
        8.0 + (position - 4.0) * 8.0
    }
}

/// Monitor gain (0..=24) -> slider position (0..=6), inverse of [`monitor_slider_to_gain`].
pub fn monitor_gain_to_slider(gain: f32) -> f32 {
    if gain <= 2.0 {
        gain
    } else if gain <= 8.0 {
        2.0 + (gain - 2.0) / 3.0
    } else {
        4.0 + (gain - 8.0) / 8.0
    }
}

pub fn profile_key_for_device(device_name: &str) -> String {
    let sanitized: String = device_name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        "windows-default".to_string()
    } else {
        format!("windows-{trimmed}")
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Local store
// ---------------------------------------------------------------------------

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(value) {
        let _ = fs::write(path, text);
    }
}

/// Maps `<base>/rust-v1/karaoke` to `<base>/compose-v1/karaoke` for one-time desktop compatibility.
fn legacy_compose_karaoke_root(karaoke_root: &Path) -> Option<PathBuf> {
    let parent = karaoke_root.parent()?;
    if parent.file_name().and_then(|name| name.to_str()) != Some("rust-v1") {
        return None;
    }
    Some(parent.parent()?.join("compose-v1").join(karaoke_root.file_name()?))
}

/// Prefers `<karaoke_root>/addons/pymss`, falling back to the already-installed compose-v1 add-on.
pub fn resolve_pymss_addon_dir(karaoke_root: &Path) -> PathBuf {
    let primary = karaoke_root.join("addons").join("pymss");
    if primary.exists() {
        return primary;
    }
    if let Some(legacy_root) = legacy_compose_karaoke_root(karaoke_root) {
        let legacy = legacy_root.join("addons").join("pymss");
        if legacy.exists() {
            return legacy;
        }
    }
    primary
}

fn sanitize_key(key: &str) -> String {
    let sanitized: String = key
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' })
        .collect();
    if sanitized.is_empty() { "_".to_string() } else { sanitized }
}

fn delete_recursively(path: &Path) {
    if !path.exists() {
        return;
    }
    if path.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                delete_recursively(&entry.path());
            }
        }
        let _ = fs::remove_dir(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else { return 0; };
    entries
        .flatten()
        .map(|entry| {
            let child = entry.path();
            match fs::metadata(&child) {
                Ok(meta) if meta.is_dir() => dir_size(&child),
                Ok(meta) => meta.len(),
                Err(_) => 0,
            }
        })
        .sum()
}

fn cleanup_audio_if_unreferenced(path: &str, records: &[KaraokeRecord]) {
    if path.trim().is_empty() {
        return;
    }
    if records
        .iter()
        .any(|record| !record.deleted && record.local_audio_path.as_deref() == Some(path))
    {
        return;
    }
    let _ = fs::remove_file(path);
}

/// Persists karaoke server config, local record history, latency profiles, playlist and stem caches.
#[derive(Debug, Clone)]
pub struct KaraokeLocalStore {
    root_dir: PathBuf,
}

impl Default for KaraokeLocalStore {
    fn default() -> Self {
        Self::new(data_root().join("karaoke"))
    }
}

impl KaraokeLocalStore {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self { root_dir: root_dir.into() }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    // ---- config ----

    pub fn load_config(&self) -> KaraokeServerConfig {
        let config_file = self.root_dir.join("karaoke-config.json");
        if let Some(mut config) = read_json::<KaraokeServerConfig>(&config_file) {
            if !config.cloud_ai_explicit {
                config.use_local_ai_compute = true;
            }
            return config;
        }
        if let Some(legacy_file) =
            legacy_compose_karaoke_root(&self.root_dir).map(|root| root.join("karaoke-config.json"))
        {
            if let Some(mut config) = read_json::<KaraokeServerConfig>(&legacy_file) {
                if !config.cloud_ai_explicit {
                    config.use_local_ai_compute = true;
                }
                write_json(&config_file, &config);
                return config;
            }
        }
        KaraokeServerConfig::default()
    }

    pub fn save_config(&self, config: &KaraokeServerConfig) {
        write_json(&self.root_dir.join("karaoke-config.json"), config);
        if config.is_karaoke_ready() { self.purge_non_ai_stem_caches(); }

    }

    // ---- records ----

    fn load_records(&self) -> Vec<KaraokeRecord> {
        read_json(&self.root_dir.join("karaoke-records.json")).unwrap_or_default()
    }

    fn write_records(&self, records: &[KaraokeRecord]) {
        write_json(&self.root_dir.join("karaoke-records.json"), records);
    }

    pub fn list_records(&self, song_key: Option<&str>) -> Vec<KaraokeRecord> {
        let mut records: Vec<KaraokeRecord> = self
            .load_records()
            .into_iter()
            .filter(|record| {
                !record.deleted && song_key.map_or(true, |key| record.song_key == key)
            })
            .collect();
        records.sort_by(|a, b| b.sung_at.cmp(&a.sung_at));
        records
    }

    pub fn save_record(&self, record: KaraokeRecord) {
        let existing = self.load_records();
        let previous = existing.iter().find(|r| r.record_id == record.record_id).cloned();
        let mut updated: Vec<KaraokeRecord> = existing
            .into_iter()
            .filter(|r| r.record_id != record.record_id)
            .collect();
        updated.push(record.clone());
        self.write_records(&updated);
        if let Some(previous) = previous {
            if let Some(old_audio) = previous
                .local_audio_path
                .as_deref()
                .filter(|path| !path.trim().is_empty())
            {
                if record.local_audio_path.as_deref() != Some(old_audio) {
                    cleanup_audio_if_unreferenced(old_audio, &updated);
                }
            }
        }
    }

    pub fn delete_record(&self, record_id: &str) {
        let existing = self.load_records();
        let Some(target) = existing.iter().find(|r| r.record_id == record_id).cloned() else {
            return;
        };
        let tombstone = KaraokeRecord {
            deleted: true,
            updated_at: now_ms().max(target.updated_at.saturating_add(1)),
            local_audio_path: None,
            ..target.clone()
        };
        let updated: Vec<KaraokeRecord> = existing
            .into_iter()
            .map(|record| {
                if record.record_id == record_id {
                    tombstone.clone()
                } else {
                    record
                }
            })
            .collect();
        self.write_records(&updated);
        if let Some(path) = target.local_audio_path.as_deref() {
            cleanup_audio_if_unreferenced(path, &updated);
        }
    }

    // ---- playlist ----

    fn load_playlist_raw(&self) -> Vec<KaraokePlaylistItem> {
        read_json(&self.root_dir.join("karaoke-playlist.json")).unwrap_or_default()
    }

    fn write_playlist_raw(&self, items: &[KaraokePlaylistItem]) {
        write_json(&self.root_dir.join("karaoke-playlist.json"), items);
    }

    pub fn list_playlist(&self) -> Vec<KaraokePlaylistItem> {
        let _guard = PLAYLIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<KaraokePlaylistItem> = self
            .load_playlist_raw()
            .into_iter()
            .filter(|item| !item.deleted)
            .collect();
        items.sort_by(|a, b| b.added_at.cmp(&a.added_at));
        items
    }

    pub fn add_to_playlist(&self, item: KaraokePlaylistItem) {
        let _guard = PLAYLIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ms();
        let mut normalized = item;
        if normalized.added_at == 0 {
            normalized.added_at = now;
        }
        if normalized.updated_at == 0 {
            normalized.updated_at = now;
        }
        let mut updated: Vec<KaraokePlaylistItem> = self
            .load_playlist_raw()
            .into_iter()
            .filter(|existing| existing.song_key != normalized.song_key)
            .collect();
        updated.push(normalized);
        self.write_playlist_raw(&updated);
    }

    pub fn remove_from_playlist(&self, song_key: &str) {
        let _guard = PLAYLIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let existing = self.load_playlist_raw();
        let Some(target) = existing.iter().find(|item| item.song_key == song_key).cloned() else {
            return;
        };
        if target.deleted {
            return;
        }
        let tombstone = KaraokePlaylistItem {
            deleted: true,
            updated_at: now_ms().max(target.updated_at.saturating_add(1)),
            ..target
        };
        let updated: Vec<KaraokePlaylistItem> = existing
            .into_iter()
            .map(|item| {
                if item.song_key == song_key {
                    tombstone.clone()
                } else {
                    item
                }
            })
            .collect();
        self.write_playlist_raw(&updated);
    }

    /// Merges server playlist rows by `updated_at` (last write wins) and returns active items.
    pub fn merge_remote_playlist(
        &self,
        remote_items: Vec<KaraokePlaylistItem>,
    ) -> Vec<KaraokePlaylistItem> {
        let _guard = PLAYLIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut merged: Vec<KaraokePlaylistItem> = Vec::new();
        for item in self.load_playlist_raw() {
            if let Some(existing) = merged.iter_mut().find(|i| i.song_key == item.song_key) {
                *existing = item;
            } else {
                merged.push(item);
            }
        }
        for remote in remote_items {
            if let Some(local) = merged.iter_mut().find(|i| i.song_key == remote.song_key) {
                if remote.updated_at > local.updated_at {
                    *local = remote;
                } else if remote.updated_at == local.updated_at
                    && remote.stem_ready
                    && !local.stem_ready
                {
                    local.stem_ready = true;
                }
            } else {
                merged.push(remote);
            }
        }
        self.write_playlist_raw(&merged);
        let mut active: Vec<KaraokePlaylistItem> =
            merged.into_iter().filter(|item| !item.deleted).collect();
        active.sort_by(|a, b| b.added_at.cmp(&a.added_at));
        active
    }

    // ---- latency profiles ----

    fn load_latencies(&self) -> Vec<LatencyProfile> {
        read_json(&self.root_dir.join("karaoke-latency.json")).unwrap_or_default()
    }

    pub fn list_latency_profiles(&self) -> Vec<LatencyProfile> {
        self.load_latencies()
    }

    pub fn get_latency(&self, profile_key: &str) -> Option<LatencyProfile> {
        self.load_latencies()
            .into_iter()
            .find(|profile| profile.profile_key == profile_key)
    }

    pub fn save_latency(&self, profile: LatencyProfile) {
        let mut updated: Vec<LatencyProfile> = self
            .load_latencies()
            .into_iter()
            .filter(|existing| existing.profile_key != profile.profile_key)
            .collect();
        updated.push(profile);
        write_json(&self.root_dir.join("karaoke-latency.json"), &updated);
    }

    // ---- directories & stem cache ----

    pub fn works_dir(&self) -> PathBuf {
        let dir = self.root_dir.join("karaoke-works");
        let _ = fs::create_dir_all(&dir);
        dir
    }

    pub fn models_dir(&self) -> PathBuf {
        let dir = self.root_dir.join("models");
        let _ = fs::create_dir_all(&dir);
        dir
    }

    pub fn local_ai_model_path(&self) -> PathBuf {
        self.models_dir().join("UVR-MDX-NET-Inst_Main.onnx")
    }

    pub fn crepe_model_path(&self) -> PathBuf {
        self.models_dir().join("crepe_small.onnx")
    }

    pub fn resolve_pymss_addon_dir(&self) -> PathBuf {
        resolve_pymss_addon_dir(&self.root_dir)
    }

    pub fn pymss_addon_dir(&self) -> PathBuf {
        self.resolve_pymss_addon_dir()
    }

    pub fn pymss_models_dir(&self) -> PathBuf {
        let dir = self.pymss_addon_dir().join("models");
        let _ = fs::create_dir_all(&dir);
        dir
    }

    pub fn stem_cache_path(&self, stem_key: &str) -> PathBuf {
        self.root_dir.join("stems-cache").join(sanitize_key(stem_key))
    }

    pub fn stem_cache_dir(&self, stem_key: &str) -> PathBuf {
        let dir = self.stem_cache_path(stem_key);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    pub fn is_valid_ai_stem_cache(&self, stem_key: &str) -> bool {
        super::karaoke_prep::cached_stems(self, stem_key, &self.load_config()).is_ok()
    }

    pub fn delete_stem_cache(&self, stem_key: &str) {
        delete_recursively(&self.stem_cache_path(stem_key));
    }

    /// Deletes cached stems whose `source.txt` is missing or is not an AI source.
    pub fn purge_non_ai_stem_caches(&self) -> usize {
        let cache_root = self.root_dir.join("stems-cache");
        let Ok(entries) = fs::read_dir(&cache_root) else { return 0; };
        let mut deleted = 0;
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() || super::karaoke_prep::cache_busy(&dir) {
                continue;
            }
            let source = fs::read_to_string(dir.join("source.txt"))
                .map(|text| text.trim().to_string())
                .ok();
            if !matches!(source.as_deref(), Some("cloud_ai" | "local_ai")) {
                delete_recursively(&dir);
                deleted += 1;
            }
        }
        deleted
    }

    /// Deletes least-recently-modified cached stems until total size fits `max_bytes`.
    pub fn prune_stems_cache<I, S>(&self, max_bytes: u64, keep_keys: I) -> u64
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let keep: Vec<String> = keep_keys
            .into_iter()
            .map(|key| key.as_ref().to_string())
            .collect();
        let cache_root = self.root_dir.join("stems-cache");
        let Ok(entries) = fs::read_dir(&cache_root) else { return 0; };
        let mut dirs: Vec<(PathBuf, String, u64, SystemTime)> = Vec::new();
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let key = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let bytes = dir_size(&dir);
            let modified = fs::metadata(&dir).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
            dirs.push((dir, key, bytes, modified));
        }
        let mut total: u64 = dirs.iter().map(|entry| entry.2).sum();
        let mut freed = 0;
        dirs.sort_by(|a, b| a.3.cmp(&b.3));
        for (dir, key, bytes, _) in dirs {
            if total <= max_bytes {
                break;
            }
            if keep.iter().any(|kept| kept == &key) || super::karaoke_prep::cache_busy(&dir) {
                continue;
            }
            delete_recursively(&dir);
            total = total.saturating_sub(bytes);
            freed += bytes;
        }
        freed
    }
}

// ---------------------------------------------------------------------------
// YIN pitch detector & pitch track extraction
// ---------------------------------------------------------------------------

pub struct YinPitchDetector {
    pub sample_rate: u32,
    pub frame_size: usize,
    pub min_freq: f32,
    pub max_freq: f32,
    pub rms_threshold: f32,
    pub yin_threshold: f32,
    min_tau: usize,
    max_tau: usize,
    window_size: usize,
}

impl Default for YinPitchDetector {
    fn default() -> Self {
        Self::new(SAMPLE_RATE, PITCH_FRAME_SIZE)
    }
}

impl YinPitchDetector {
    pub fn new(sample_rate: u32, frame_size: usize) -> Self {
        let min_freq = 75.0;
        let max_freq = 1050.0;
        let min_tau = ((sample_rate as f32 / max_freq) as usize).max(2);
        let max_tau = (frame_size / 2).saturating_sub(1).min(sample_rate as usize / min_freq as usize);
        let window_size = frame_size.saturating_sub(max_tau).min(frame_size / 2);
        Self {
            sample_rate,
            frame_size,
            min_freq,
            max_freq,
            rms_threshold: 0.008,
            yin_threshold: 0.15,
            min_tau,
            max_tau,
            window_size,
        }
    }

    /// Returns a fractional MIDI note number, or `None` for silence/unvoiced input.
    pub fn detect_midi(&self, frame: &[f32]) -> Option<f32> {
        if frame.len() < self.frame_size || self.max_tau <= self.min_tau || self.window_size == 0 {
            return None;
        }
        let mut energy = 0.0f64;
        for &sample in &frame[..self.window_size] {
            energy += (sample as f64) * (sample as f64);
        }
        let rms = (energy / self.window_size as f64).sqrt() as f32;
        if rms < self.rms_threshold {
            return None;
        }

        // Difference function d(tau).
        let mut difference = vec![0.0f32; self.max_tau + 2];
        for tau in 1..=self.max_tau {
            let mut sum = 0.0f32;
            for j in 0..self.window_size {
                let delta = frame[j] - frame[j + tau];
                sum += delta * delta;
            }
            difference[tau] = sum;
        }

        // Cumulative mean normalized difference function (CMNDF).
        let mut cumulative = vec![0.0f32; self.max_tau + 2];
        cumulative[0] = 1.0;
        let mut running_sum = 0.0f32;
        for tau in 1..=self.max_tau {
            running_sum += difference[tau];
            cumulative[tau] =
                if running_sum > 1e-12 { difference[tau] * tau as f32 / running_sum } else { 1.0 };
        }

        // First dip below threshold, then descend to its local minimum.
        let mut best_tau: isize = -1;
        for tau in self.min_tau..=self.max_tau {
            if cumulative[tau] < self.yin_threshold {
                let mut t = tau;
                while t + 1 <= self.max_tau && cumulative[t + 1] < cumulative[t] {
                    t += 1;
                }
                best_tau = t as isize;
                break;
            }
        }
        if best_tau < 0 {
            // Fallback to the global minimum, rejecting clearly unvoiced frames.
            let mut min_found = self.min_tau;
            for tau in self.min_tau..=self.max_tau {
                if cumulative[tau] < cumulative[min_found] {
                    min_found = tau;
                }
            }
            if cumulative[min_found] > 0.5 {
                return None;
            }
            best_tau = min_found as isize;
        }
        let best_tau = best_tau as usize;

        // Parabolic interpolation around best_tau.
        let mut better_tau = best_tau as f32;
        if best_tau > self.min_tau && best_tau < self.max_tau {
            let x0 = cumulative[best_tau - 1];
            let x1 = cumulative[best_tau];
            let x2 = cumulative[best_tau + 1];
            let denominator = 2.0 * (2.0 * x1 - x0 - x2);
            if denominator.abs() > 1e-9 {
                let delta = (x2 - x0) / denominator;
                if delta.abs() <= 1.0 {
                    better_tau = best_tau as f32 + delta;
                }
            }
        }
        if better_tau <= 0.0 {
            return None;
        }
        let frequency = self.sample_rate as f32 / better_tau;
        if !(self.min_freq..=self.max_freq).contains(&frequency) {
            return None;
        }
        Some(69.0 + 12.0 * (frequency / 440.0).log2())
    }
}

fn read_f32_le(bytes: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
}

/// Reads until `buf` is full or EOF. Returns bytes read.
fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..])? {
            0 => break,
            n => total += n,
        }
    }
    Ok(total)
}

fn median_of(values: &[f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    }
}

/// Extracts a reference pitch track from a vocal stem using streaming YIN detection.
/// Version 2 without accompaniment; version 4 when Goertzel instrument-bleed rejection runs.
pub fn extract_local_pitch_track(
    voc_pcm: &Path,
    channels: usize,
    acc_pcm: Option<&Path>,
) -> Result<PitchTrack> {
    ensure!(channels == 1 || channels == 2, "channels must be 1 or 2");
    if acc_pcm.is_some() {
        ensure!(channels == 2, "instrument bleed rejection requires stereo vocal PCM");
    }
    let sample_rate = SAMPLE_RATE;
    let hop_ms = PITCH_HOP_MS;
    let frame_size = PITCH_FRAME_SIZE;
    let hop_samples = sample_rate as usize * hop_ms as usize / 1000;
    let frame_bytes = channels * MONO_F32_BYTES_PER_FRAME;
    let chunk_bytes = PCM_CHUNK_FRAMES * frame_bytes;
    let mut bytes = vec![0u8; chunk_bytes];
    let detector = YinPitchDetector::new(sample_rate, frame_size);
    let mut ring = vec![0.0f32; frame_size];
    let mut frame = vec![0.0f32; frame_size];
    let mut write_pos = 0usize;
    let mut total_samples = 0u64;
    let mut since_emit = 0usize;
    let mut raw_midi: Vec<Option<f32>> = Vec::new();
    let mut raw_rms: Vec<f32> = Vec::new();

    let file = retry_sharing(|| File::open(voc_pcm))
        .with_context(|| format!("Failed to open vocal PCM: {}", voc_pcm.display()))?;
    let mut reader = BufReader::new(file);
    loop {
        let read = read_up_to(&mut reader, &mut bytes)?;
        if read == 0 {
            break;
        }
        if read % frame_bytes != 0 {
            bail!("vocal PCM is not a whole number of float32 frames");
        }
        let frames = read / frame_bytes;
        for i in 0..frames {
            let base = i * frame_bytes;
            let first = read_f32_le(&bytes, base);
            let mono = if channels == 1 {
                first
            } else {
                (first + read_f32_le(&bytes, base + MONO_F32_BYTES_PER_FRAME)) * 0.5
            };
            ring[write_pos] = mono;
            write_pos += 1;
            if write_pos >= frame_size {
                write_pos = 0;
            }
            total_samples += 1;
            since_emit += 1;
            if total_samples >= frame_size as u64 && since_emit >= hop_samples {
                for (n, sample) in frame.iter_mut().enumerate() {
                    *sample = ring[(write_pos + n) % frame_size];
                }
                let mut energy = 0.0f64;
                for &sample in &frame {
                    energy += (sample as f64) * (sample as f64);
                }
                raw_rms.push((energy / frame_size as f64).sqrt() as f32);
                raw_midi.push(detector.detect_midi(&frame));
                since_emit = 0;
            }
        }
        if read < chunk_bytes {
            break;
        }
    }

    if let Some(acc) = acc_pcm {
        let vocals = downmix_and_resample_to_16k(voc_pcm, sample_rate)?;
        let backing = downmix_and_resample_to_16k(acc, sample_rate)?;
        reject_instrument_bleed(
            &mut raw_midi,
            &vocals,
            &backing,
            CREPE_SAMPLE_RATE as usize * hop_ms as usize / 1000,
            frame_size / 2 * CREPE_SAMPLE_RATE as usize / sample_rate as usize,
        );
    }
    let bars = segment_pitch_frames_to_bars(&raw_midi, &raw_rms, hop_ms, 3, 140);
    Ok(PitchTrack {
        version: if acc_pcm.is_none() { 2 } else { 4 },
        sample_rate,
        hop_ms,
        bars,
    })
}

/// Streaming downmix of stereo f32 PCM to mono 16 kHz with a 31-tap Hann-windowed FIR.
fn downmix_and_resample_to_16k(pcm_path: &Path, sample_rate: u32) -> Result<Vec<f32>> {
    let file = retry_sharing(|| File::open(pcm_path))
        .with_context(|| format!("Failed to open PCM: {}", pcm_path.display()))?;
    let total_frames = (file.metadata()?.len() / STEREO_F32_BYTES_PER_FRAME as u64) as usize;
    if total_frames == 0 {
        return Ok(Vec::new());
    }
    let mut mono = vec![0.0f32; total_frames];
    let mut bytes = vec![0u8; PCM_CHUNK_FRAMES * STEREO_F32_BYTES_PER_FRAME];
    let mut reader = BufReader::new(file);
    let mut written = 0usize;
    while written < mono.len() {
        let want_frames = (mono.len() - written).min(PCM_CHUNK_FRAMES);
        let want_bytes = want_frames * STEREO_F32_BYTES_PER_FRAME;
        let total = read_up_to(&mut reader, &mut bytes[..want_bytes])?;
        let frames = total / STEREO_F32_BYTES_PER_FRAME;
        if frames == 0 {
            break;
        }
        for i in 0..frames {
            let base = i * STEREO_F32_BYTES_PER_FRAME;
            let left = read_f32_le(&bytes, base);
            let right = read_f32_le(&bytes, base + MONO_F32_BYTES_PER_FRAME);
            mono[written + i] = (left + right) * 0.5;
        }
        written += frames;
        if total < want_bytes {
            break;
        }
    }
    if written == 0 {
        return Ok(Vec::new());
    }

    let taps = 31usize;
    let half = taps / 2;
    let cutoff = 0.45 * CREPE_SAMPLE_RATE as f64 / sample_rate as f64;
    let mut kernel = vec![0.0f64; taps];
    for (index, value) in kernel.iter_mut().enumerate() {
        let n = index as isize - half as isize;
        let sinc = if n == 0 {
            2.0 * cutoff
        } else {
            (2.0 * PI * cutoff * n as f64).sin() / (PI * n as f64)
        };
        let window = 0.5 - 0.5 * (2.0 * PI * index as f64 / (taps - 1) as f64).cos();
        *value = sinc * window;
    }
    let kernel_sum: f64 = kernel.iter().sum();
    if kernel_sum != 0.0 {
        for value in &mut kernel {
            *value /= kernel_sum;
        }
    }
    let mut filtered = vec![0.0f32; written];
    for (i, slot) in filtered.iter_mut().enumerate() {
        let mut sum = 0.0f64;
        for k in 0..taps {
            let source = i as isize + k as isize - half as isize;
            if source >= 0 && (source as usize) < written {
                sum += mono[source as usize] as f64 * kernel[k];
            }
        }
        *slot = sum as f32;
    }

    let ratio = sample_rate as f64 / CREPE_SAMPLE_RATE as f64;
    let out_count = if written <= 1 { written } else { ((written - 1) as f64 / ratio) as usize + 1 };
    let mut down = vec![0.0f32; out_count];
    for (j, slot) in down.iter_mut().enumerate() {
        let position = j as f64 * ratio;
        let index = position as usize;
        if index >= written {
            break;
        }
        let fraction = (position - index as f64) as f32;
        let first = filtered[index];
        let second = if index + 1 < written { filtered[index + 1] } else { first };
        *slot = first + (second - first) * fraction;
    }
    Ok(down)
}

/// Goertzel harmonic-power check (64 ms Hann window, 10 dB margin) against `backing` at 16 kHz.
fn reject_instrument_bleed(
    notes: &mut [Option<f32>],
    vocals: &[f32],
    backing: &[f32],
    hop: usize,
    offset: usize,
) {
    let window_size = 1024usize;
    let mut window = [0.0f64; 1024];
    for (n, value) in window.iter_mut().enumerate() {
        *value = 0.5 - 0.5 * (2.0 * PI * n as f64 / (window_size - 1) as f64).cos();
    }
    let limit = vocals.len().min(backing.len());
    for i in 0..notes.len() {
        let Some(midi) = notes[i] else { continue; };
        let start = i as isize * hop as isize + offset as isize - (window_size / 2) as isize;
        if start < 0 {
            continue;
        }
        let start = start as usize;
        if start + window_size > limit {
            continue;
        }
        let hz = 440.0 * 2.0f64.powf((midi as f64 - 69.0) / 12.0);
        let mut voice_power = 0.0f64;
        let mut backing_power = 0.0f64;
        for h in 1..=3 {
            let c = 2.0 * (2.0 * PI * hz * h as f64 / CREPE_SAMPLE_RATE as f64).cos();
            let (mut v1, mut v2, mut a1, mut a2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            for n in 0..window_size {
                let v = vocals[start + n] as f64 * window[n] + c * v1 - v2;
                let a = backing[start + n] as f64 * window[n] + c * a1 - a2;
                v2 = v1;
                v1 = v;
                a2 = a1;
                a1 = a;
            }
            voice_power += v1 * v1 + v2 * v2 - c * v1 * v2;
            backing_power += a1 * a1 + a2 * a2 - c * a1 * a2;
        }
        if backing_power > 10.0 * voice_power {
            notes[i] = None;
        }
    }
}

/// Pitch v2 segmentation: adaptive RMS gate, octave-glitch fix, 7-frame median, hysteresis
/// lock, 100 ms same-note gap bridge and 140 ms minimum bar duration.
fn segment_pitch_frames_to_bars(
    raw_midis: &[Option<f32>],
    raw_rms: &[f32],
    hop_ms: u32,
    median_radius: usize,
    min_bar_ms: u64,
) -> Vec<PitchBar> {
    if raw_midis.is_empty() {
        return Vec::new();
    }
    let rms_threshold = 0.015f32.max(median_of(raw_rms) * 0.22);
    let gated: Vec<Option<f32>> = raw_midis
        .iter()
        .enumerate()
        .map(|(i, midi)| {
            let rms = raw_rms.get(i).copied().unwrap_or(0.0);
            midi.filter(|_| rms >= rms_threshold)
        })
        .collect();

    let corrected: Vec<Option<f32>> = gated
        .iter()
        .enumerate()
        .map(|(i, value)| {
            let midi = (*value)?;
            let neighbors: Vec<f32> = [i.checked_sub(4), Some(i + 4)]
                .into_iter()
                .flatten()
                .filter_map(|idx| gated.get(idx).copied().flatten())
                .collect();
            let first_diff = neighbors.first().map(|neighbor| midi - *neighbor);
            let octave_off = match first_diff {
                Some(first) => {
                    (10.5..=13.5).contains(&first.abs())
                        && neighbors.iter().all(|neighbor| {
                            let diff = midi - *neighbor;
                            (10.5..=13.5).contains(&diff.abs()) && (diff > 0.0) == (first > 0.0)
                        })
                }
                None => false,
            };
            Some(if octave_off {
                midi - if first_diff.unwrap() > 0.0 { 12.0 } else { -12.0 }
            } else {
                midi
            })
        })
        .collect();

    let smoothed: Vec<Option<f32>> = (0..corrected.len())
        .map(|i| {
            let mut window: Vec<f32> = Vec::new();
            for offset in -(median_radius as isize)..=(median_radius as isize) {
                if let Some(value) = i.checked_add_signed(offset).and_then(|idx| corrected.get(idx).copied().flatten()) {
                    window.push(value);
                }
            }
            if window.len() >= 4 {
                window.sort_by(|a, b| a.total_cmp(b));
                Some(window[window.len() / 2])
            } else {
                None
            }
        })
        .collect();

    let mut locked: Vec<Option<i32>> = Vec::with_capacity(smoothed.len());
    let mut lock: Option<i32> = None;
    let mut candidate: Option<i32> = None;
    let mut candidate_frames = 0i32;
    for value in smoothed {
        let Some(value) = value else {
            locked.push(None);
            lock = None;
            candidate = None;
            candidate_frames = 0;
            continue;
        };
        let Some(current) = lock else {
            let note = value.round() as i32;
            lock = Some(note);
            locked.push(Some(note));
            continue;
        };
        if (value - current as f32).abs() <= 0.65 {
            candidate = None;
            candidate_frames = 0;
            locked.push(Some(current));
            continue;
        }
        let quantized = value.round() as i32;
        if quantized == current {
            candidate = None;
            candidate_frames = 0;
            locked.push(Some(current));
            continue;
        }
        if candidate == Some(quantized) {
            candidate_frames += 1;
        } else {
            candidate = Some(quantized);
            candidate_frames = 1;
        }
        if candidate_frames >= 3 {
            lock = Some(quantized);
            candidate = None;
            candidate_frames = 0;
        }
        locked.push(lock);
    }

    let mut segments: Vec<(i32, usize, usize)> = Vec::new();
    let mut index = 0;
    while index < locked.len() {
        let Some(note) = locked[index] else {
            index += 1;
            continue;
        };
        let mut end = index + 1;
        while end < locked.len() && locked[end] == Some(note) {
            end += 1;
        }
        segments.push((note, index, end));
        index = end;
    }

    let mut merged: Vec<(i32, usize, usize)> = Vec::new();
    for segment in segments {
        match merged.last_mut() {
            Some(last)
                if last.0 == segment.0 && (segment.1 - last.2) as u64 * hop_ms as u64 <= 100 =>
            {
                last.2 = last.2.max(segment.2);
            }
            _ => merged.push(segment),
        }
    }

    merged
        .into_iter()
        .filter_map(|(midi, start, end)| {
            let start_ms = start as u64 * hop_ms as u64;
            let end_ms = end as u64 * hop_ms as u64;
            if end_ms.saturating_sub(start_ms) < min_bar_ms {
                None
            } else {
                Some(PitchBar { start_ms, end_ms, midi: midi as f32 })
            }
        })
        .collect()
}

/// Upgrades legacy v1 pitch tracks: snaps bars to integer MIDI, merges adjacent same-note
/// bars with gaps up to 100 ms, and drops bars shorter than 140 ms.
pub fn smooth_pitch_track(track: PitchTrack) -> PitchTrack {
    if track.version >= 2 || track.bars.is_empty() {
        return track;
    }
    let mut merged: Vec<PitchBar> = Vec::new();
    for bar in &track.bars {
        let snapped = bar.midi.round();
        match merged.last_mut() {
            Some(last) if last.midi == snapped && bar.start_ms <= last.end_ms + 100 => {
                last.end_ms = last.end_ms.max(bar.end_ms);
            }
            _ => merged.push(PitchBar {
                start_ms: bar.start_ms,
                end_ms: bar.end_ms,
                midi: snapped,
            }),
        }
    }
    let bars = merged
        .into_iter()
        .filter(|bar| bar.end_ms.saturating_sub(bar.start_ms) >= 140)
        .collect();
    PitchTrack { version: 2, bars, ..track }
}

// ---------------------------------------------------------------------------
// Scorer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PitchVerdict {
    Perfect,
    Good,
    Miss,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PitchHitResult {
    pub target_midi: Option<f32>,
    pub semitones_off: Option<f32>,
    pub verdict: Option<PitchVerdict>,
    pub rhythm_hit: bool,
    pub combo: i32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct KaraokeScoreSummary {
    pub total_score: f32,
    pub pitch_score: f32,
    pub rhythm_score: f32,
    pub grade: String,
}

#[derive(Debug, Clone, Copy)]
struct FrameRecord {
    position_ms: u64,
    points: f32,
    pitch_points: f32,
    rhythm_hit: bool,
}

pub struct KaraokeScorer {
    bars: Vec<PitchBar>,
    frames: Vec<FrameRecord>,
    combo: i32,
    semitone_offset: i32,
}

impl KaraokeScorer {
    pub fn new(bars: Vec<PitchBar>) -> Self {
        Self { bars, frames: Vec::new(), combo: 0, semitone_offset: 0 }
    }

    pub fn set_semitone_offset(&mut self, semitones: i32) {
        self.semitone_offset = semitones;
    }

    pub fn current_combo(&self) -> i32 {
        self.combo
    }

    fn target_bar_at(&self, position_ms: u64) -> Option<PitchBar> {
        // Bars are normally sorted by start_ms; linear scan keeps arbitrary input safe.
        self.bars
            .iter()
            .copied()
            .find(|bar| position_ms >= bar.start_ms && position_ms < bar.end_ms)
    }

    pub fn evaluate_frame(&mut self, position_ms: u64, sung_midi: Option<f32>) -> PitchHitResult {
        let Some(bar) = self.target_bar_at(position_ms) else {
            return PitchHitResult {
                target_midi: None,
                semitones_off: None,
                verdict: None,
                rhythm_hit: false,
                combo: self.combo,
            };
        };
        let target_midi = bar.midi + self.semitone_offset as f32;
        let Some(sung) = sung_midi else {
            self.combo = 0;
            self.frames.push(FrameRecord {
                position_ms,
                points: 0.0,
                pitch_points: 0.0,
                rhythm_hit: false,
            });
            return PitchHitResult {
                target_midi: Some(target_midi),
                semitones_off: None,
                verdict: Some(PitchVerdict::Miss),
                rhythm_hit: false,
                combo: self.combo,
            };
        };

        let diff = sung - target_midi;
        // Octave folding: singing an octave above/below the reference is still acceptable.
        let folded_diff = diff.abs().min((diff - 12.0).abs()).min((diff + 12.0).abs());
        let verdict = if folded_diff <= 0.8 {
            PitchVerdict::Perfect
        } else if folded_diff <= 1.6 {
            PitchVerdict::Good
        } else {
            PitchVerdict::Miss
        };
        let pitch_points = match verdict {
            PitchVerdict::Perfect => 1.0,
            PitchVerdict::Good => 0.75,
            PitchVerdict::Miss => 0.0,
        };
        let rhythm_hit = true;
        let total_points = pitch_points * 0.7 + 0.3;
        if verdict == PitchVerdict::Miss {
            self.combo = 0;
        } else {
            self.combo += 1;
        }
        self.frames.push(FrameRecord {
            position_ms,
            points: total_points,
            pitch_points,
            rhythm_hit,
        });
        PitchHitResult {
            target_midi: Some(target_midi),
            semitones_off: Some(folded_diff),
            verdict: Some(verdict),
            rhythm_hit,
            combo: self.combo,
        }
    }

    /// Grade for frames inside `[line_start_ms, line_end_ms]`, or `None` when the line has no frames.
    pub fn finish_line(&self, line_start_ms: u64, line_end_ms: u64) -> Option<&'static str> {
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for frame in &self.frames {
            if frame.position_ms >= line_start_ms && frame.position_ms <= line_end_ms {
                sum += frame.points as f64;
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let score = sum as f32 * 100.0 / count as f32;
        Some(karaoke_grade(score))
    }

    pub fn summary(&self) -> KaraokeScoreSummary {
        if self.frames.is_empty() {
            return KaraokeScoreSummary {
                total_score: 0.0,
                pitch_score: 0.0,
                rhythm_score: 0.0,
                grade: karaoke_grade(0.0).to_string(),
            };
        }
        let count = self.frames.len() as f32;
        let points: f64 = self.frames.iter().map(|frame| frame.points as f64).sum();
        let pitch: f64 = self.frames.iter().map(|frame| frame.pitch_points as f64).sum();
        let rhythm_hits = self.frames.iter().filter(|frame| frame.rhythm_hit).count();
        let total_score = points as f32 * 100.0 / count;
        let pitch_score = pitch as f32 * 100.0 / count;
        let rhythm_score = rhythm_hits as f32 * 100.0 / count;
        KaraokeScoreSummary {
            total_score,
            pitch_score,
            rhythm_score,
            grade: karaoke_grade(total_score).to_string(),
        }
    }

    /// Drops frames at or after `position_ms` (for rewind) and restores the trailing combo.
    pub fn rewind_to(&mut self, position_ms: u64) {
        self.frames.retain(|frame| frame.position_ms < position_ms);
        self.combo = 0;
        for frame in self.frames.iter().rev() {
            if frame.pitch_points > 0.0 {
                self.combo += 1;
            } else {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Mid-side separator & WAV mixer
// ---------------------------------------------------------------------------

/// Offline fallback separation on interleaved stereo float32 PCM: a one-pole 150 Hz low-pass
/// keeps the bass in the accompaniment while the center vocal is written to both vocal channels.
/// Guarantees `acc + voc == input` per sample within float rounding.
pub fn separate_mid_side_pcm(decoded_pcm: &Path, acc_out: &Path, voc_out: &Path) -> Result<()> {
    if let Some(parent) = acc_out.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(parent) = voc_out.parent() {
        fs::create_dir_all(parent)?;
    }
    let chunk_bytes = PCM_CHUNK_FRAMES * STEREO_F32_BYTES_PER_FRAME;
    let file = retry_sharing(|| File::open(decoded_pcm))
        .with_context(|| format!("Failed to open PCM: {}", decoded_pcm.display()))?;
    let mut input = BufReader::new(file);
    let acc_file = retry_sharing(|| File::create(acc_out))
        .with_context(|| format!("Failed to create accompaniment PCM: {}", acc_out.display()))?;
    let voc_file =
        retry_sharing(|| File::create(voc_out)).with_context(|| format!("Failed to create vocal PCM: {}", voc_out.display()))?;
    let mut acc_writer = BufWriter::new(acc_file);
    let mut voc_writer = BufWriter::new(voc_file);
    let low_pass_alpha = 1.0f32 - (-2.0 * PI * 150.0 / SAMPLE_RATE as f64).exp() as f32;
    let mut low_pass_state = 0.0f32;
    let mut in_bytes = vec![0u8; chunk_bytes];
    let mut acc_bytes = vec![0u8; chunk_bytes];
    let mut voc_bytes = vec![0u8; chunk_bytes];
    loop {
        let read = read_up_to(&mut input, &mut in_bytes)?;
        if read == 0 {
            break;
        }
        if read % STEREO_F32_BYTES_PER_FRAME != 0 {
            bail!("PCM file is not a whole number of stereo float32 frames");
        }
        let frames = read / STEREO_F32_BYTES_PER_FRAME;
        for i in 0..frames {
            let base = i * STEREO_F32_BYTES_PER_FRAME;
            let left = read_f32_le(&in_bytes, base);
            let right = read_f32_le(&in_bytes, base + MONO_F32_BYTES_PER_FRAME);
            let mid = (left + right) * 0.5;
            low_pass_state += low_pass_alpha * (mid - low_pass_state);
            let vocal = mid - low_pass_state;
            acc_bytes[base..base + 4].copy_from_slice(&(left - vocal).to_le_bytes());
            acc_bytes[base + 4..base + 8].copy_from_slice(&(right - vocal).to_le_bytes());
            voc_bytes[base..base + 4].copy_from_slice(&vocal.to_le_bytes());
            voc_bytes[base + 4..base + 8].copy_from_slice(&vocal.to_le_bytes());
        }
        acc_writer.write_all(&acc_bytes[..read])?;
        voc_writer.write_all(&voc_bytes[..read])?;
        if read < chunk_bytes {
            break;
        }
    }
    acc_writer.flush()?;
    voc_writer.flush()?;
    Ok(())
}

struct Comb {
    buffer: Vec<f32>,
    index: usize,
    filter_store: f32,
}

struct Allpass {
    buffer: Vec<f32>,
    index: usize,
}

/// Classic Schroeder/Freeverb reverb (parallel comb filters + series allpass filters).
struct Freeverb {
    combs: Vec<Comb>,
    allpasses: Vec<Allpass>,
    feedback: f32,
    damp1: f32,
    damp2: f32,
}

impl Freeverb {
    fn new(sample_rate: u32, preset: ReverbPreset) -> Self {
        let scale = sample_rate as f64 / SAMPLE_RATE as f64;
        let feedback = preset.room_size().clamp(0.0, 1.0) * 0.28 + 0.7;
        let damp1 = preset.damping().clamp(0.0, 1.0) * 0.4;
        let damp2 = 1.0 - damp1;
        let comb_tunings = [1116usize, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
        let allpass_tunings = [556usize, 441, 341, 225];
        let combs = comb_tunings
            .iter()
            .map(|&tuning| {
                let len = ((tuning as f64 * scale).round() as usize).max(1);
                Comb { buffer: vec![0.0; len], index: 0, filter_store: 0.0 }
            })
            .collect();
        let allpasses = allpass_tunings
            .iter()
            .map(|&tuning| {
                let len = ((tuning as f64 * scale).round() as usize).max(1);
                Allpass { buffer: vec![0.0; len], index: 0 }
            })
            .collect();
        Self { combs, allpasses, feedback, damp1, damp2 }
    }

    fn process_sample(&mut self, input: f32) -> f32 {
        let fed = input * 0.015;
        let mut comb_sum = 0.0f32;
        for comb in &mut self.combs {
            let delayed = comb.buffer[comb.index];
            comb.filter_store = delayed * self.damp2 + comb.filter_store * self.damp1;
            comb.buffer[comb.index] = fed + comb.filter_store * self.feedback;
            comb.index += 1;
            if comb.index >= comb.buffer.len() {
                comb.index = 0;
            }
            comb_sum += delayed;
        }
        let mut allpass_out = comb_sum;
        for allpass in &mut self.allpasses {
            let buffer_out = allpass.buffer[allpass.index];
            let out = -allpass_out + buffer_out;
            allpass.buffer[allpass.index] = allpass_out + buffer_out * 0.5;
            allpass.index += 1;
            if allpass.index >= allpass.buffer.len() {
                allpass.index = 0;
            }
            allpass_out = out;
        }
        allpass_out
    }

    fn process_stream(&mut self, input: &[f32], output: &mut [f32], preset: ReverbPreset) {
        if preset.wet() <= 0.0 {
            output[..input.len()].copy_from_slice(input);
            return;
        }
        let wet_mix = preset.wet().clamp(0.0, 1.0);
        for i in 0..input.len() {
            let dry = input[i];
            output[i] = dry * (1.0 - wet_mix) + self.process_sample(dry) * wet_mix * 3.0;
        }
    }
}

fn soft_clip(value: f32) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    let magnitude = value.abs();
    if magnitude <= 0.9 {
        return value;
    }
    let limited = 0.9 + 0.1 * ((magnitude - 0.9) / 0.1).tanh();
    if value < 0.0 { -limited } else { limited }
}

struct MonoF32Reader {
    file: BufReader<File>,
    remaining_frames: u64,
}

impl MonoF32Reader {
    fn open(path: &Path) -> Result<Self> {
        let file = retry_sharing(|| File::open(path))
            .with_context(|| format!("Failed to open vocal PCM: {}", path.display()))?;
        let remaining_frames = file.metadata()?.len() / MONO_F32_BYTES_PER_FRAME as u64;
        Ok(Self { file: BufReader::new(file), remaining_frames })
    }

    fn skip_frames(&mut self, count: u64) -> Result<()> {
        let target = count.min(self.remaining_frames);
        let mut skipped = 0u64;
        let mut buf = [0u8; PCM_CHUNK_FRAMES * MONO_F32_BYTES_PER_FRAME];
        while skipped < target {
            let chunk = (target - skipped).min(PCM_CHUNK_FRAMES as u64) as usize;
            let want_bytes = chunk * MONO_F32_BYTES_PER_FRAME;
            let got = read_up_to(&mut self.file, &mut buf[..want_bytes])?;
            let frames = (got / MONO_F32_BYTES_PER_FRAME) as u64;
            if frames == 0 {
                break;
            }
            skipped += frames;
            if got < want_bytes {
                break;
            }
        }
        self.remaining_frames = self.remaining_frames.saturating_sub(skipped);
        Ok(())
    }

    /// Reads up to `count` frames into `out` starting at `offset`; returns frames read.
    fn read(&mut self, out: &mut [f32], offset: usize, count: usize) -> Result<usize> {
        let want = (count as u64).min(self.remaining_frames) as usize;
        if want == 0 {
            return Ok(0);
        }
        let want_bytes = want * MONO_F32_BYTES_PER_FRAME;
        let mut bytes = vec![0u8; want_bytes];
        let got = read_up_to(&mut self.file, &mut bytes)?;
        let frames = got / MONO_F32_BYTES_PER_FRAME;
        for i in 0..frames {
            out[offset + i] = read_f32_le(&bytes, i * MONO_F32_BYTES_PER_FRAME);
        }
        if got < want_bytes {
            self.remaining_frames = 0;
        } else {
            self.remaining_frames -= frames as u64;
        }
        Ok(frames)
    }
}

/// Streams accompaniment stereo + recorded mono vocals, applies the latency offset, reverb and
/// gains, soft-clips, and writes a standard 44.1 kHz 16-bit stereo WAV. A positive `offset_ms`
/// delays the recorded vocal (`rec_idx = frame_idx - offset_frames`), matching native live review;
/// a negative value advances it.
pub fn mix_karaoke_to_wav(
    acc_pcm: &Path,
    rec_mono_pcm: &Path,
    out_wav: &Path,
    acc_gain: f32,
    vocal_gain: f32,
    offset_ms: i32,
    reverb: ReverbPreset,
) -> Result<()> {
    if let Some(parent) = out_wav.parent() {
        fs::create_dir_all(parent)?;
    }
    let acc_file = retry_sharing(|| File::open(acc_pcm))
        .with_context(|| format!("Failed to open accompaniment PCM: {}", acc_pcm.display()))?;
    let total_frames = acc_file.metadata()?.len() / STEREO_F32_BYTES_PER_FRAME as u64;
    let data_bytes = total_frames * 4;
    let mut acc_reader = BufReader::new(acc_file);
    let mut rec_reader = MonoF32Reader::open(rec_mono_pcm)?;
    let mut reverb_proc = Freeverb::new(SAMPLE_RATE, reverb);

    let offset_samples = offset_ms as i64 * SAMPLE_RATE as i64 / 1000;
    let gain_sum = acc_gain + vocal_gain;
    let headroom = if gain_sum > 1.15 { 1.15 / gain_sum } else { 1.0 };
    let acc_gain = acc_gain * headroom;
    let vocal_gain = vocal_gain * headroom;

    let out_file =
        retry_sharing(|| File::create(out_wav)).with_context(|| format!("Failed to create WAV: {}", out_wav.display()))?;
    let mut wav_out = BufWriter::new(out_file);
    let mut header = Vec::with_capacity(WAV_HEADER_BYTES);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&((36u64 + data_bytes).min(u32::MAX as u64) as u32).to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&2u16.to_le_bytes());
    header.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    header.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
    header.extend_from_slice(&4u16.to_le_bytes());
    header.extend_from_slice(&16u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&(data_bytes.min(u32::MAX as u64) as u32).to_le_bytes());
    wav_out.write_all(&header)?;

    let mut delay_remaining = 0u64;
    if offset_samples > 0 {
        delay_remaining = offset_samples as u64;
    } else if offset_samples < 0 {
        rec_reader.skip_frames((-offset_samples) as u64)?;
    }

    let mut acc_bytes = vec![0u8; PCM_CHUNK_FRAMES * STEREO_F32_BYTES_PER_FRAME];
    let mut pcm_out_bytes = vec![0u8; PCM_CHUNK_FRAMES * 4];
    let mut vocal_in = vec![0.0f32; PCM_CHUNK_FRAMES];
    let mut vocal_wet = vec![0.0f32; PCM_CHUNK_FRAMES];
    let mut frames_left = total_frames;
    while frames_left > 0 {
        let want_frames = frames_left.min(PCM_CHUNK_FRAMES as u64) as usize;
        let want_bytes = want_frames * STEREO_F32_BYTES_PER_FRAME;
        let read = read_up_to(&mut acc_reader, &mut acc_bytes[..want_bytes])?;
        if read == 0 {
            break;
        }
        if read % STEREO_F32_BYTES_PER_FRAME != 0 {
            bail!("accompaniment PCM has an incomplete frame");
        }
        let frames = read / STEREO_F32_BYTES_PER_FRAME;
        frames_left -= frames as u64;

        for value in &mut vocal_in[..frames] {
            *value = 0.0;
        }
        let mut read_offset = 0usize;
        if delay_remaining > 0 {
            let delayed = delay_remaining.min(frames as u64) as usize;
            delay_remaining -= delayed as u64;
            read_offset = delayed;
        }
        if read_offset < frames {
            rec_reader.read(&mut vocal_in, read_offset, frames - read_offset)?;
        }
        reverb_proc.process_stream(&vocal_in[..frames], &mut vocal_wet[..frames], reverb);
        for i in 0..frames {
            let base = i * STEREO_F32_BYTES_PER_FRAME;
            let acc_left = read_f32_le(&acc_bytes, base) * acc_gain;
            let acc_right = read_f32_le(&acc_bytes, base + MONO_F32_BYTES_PER_FRAME) * acc_gain;
            let vocal = vocal_wet[i] * vocal_gain;
            let left = soft_clip(acc_left + vocal);
            let right = soft_clip(acc_right + vocal);
            let left_sample = (left * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            let right_sample = (right * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            pcm_out_bytes[i * 4..i * 4 + 2].copy_from_slice(&left_sample.to_le_bytes());
            pcm_out_bytes[i * 4 + 2..i * 4 + 4].copy_from_slice(&right_sample.to_le_bytes());
        }
        wav_out.write_all(&pcm_out_bytes[..frames * 4])?;
        if read < want_bytes {
            break;
        }
    }
    wav_out.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_karaoke_models_{label}_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_stereo_f32(path: &Path, left: &[f32], right: &[f32]) {
        assert_eq!(left.len(), right.len());
        let mut bytes = Vec::with_capacity(left.len() * 8);
        for i in 0..left.len() {
            bytes.extend_from_slice(&left[i].to_le_bytes());
            bytes.extend_from_slice(&right[i].to_le_bytes());
        }
        retry_sharing(|| fs::write(path, &bytes)).unwrap();
    }

    fn write_mono_f32(path: &Path, samples: &[f32]) {
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        retry_sharing(|| fs::write(path, &bytes)).unwrap();
    }

    fn read_all_floats(path: &Path) -> Vec<f32> {
        let bytes = retry_sharing(|| fs::read(path)).unwrap();
        bytes
            .chunks_exact(4)
            .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect()
    }

    fn sine(freq: f64, size: usize, amplitude: f32) -> Vec<f32> {
        (0..size)
            .map(|i| (amplitude as f64 * (TAU as f64 * freq * i as f64 / 44100.0).sin()) as f32)
            .collect()
    }

    #[test]
    fn song_key_stem_key_and_grades() {
        let key = karaoke_song_key("晴天", "周杰伦 / 方文山");
        assert_eq!(key, karaoke_song_key(" 晴 天 ", "周杰伦"));
        assert_eq!(key.len(), 16);
        assert!(key.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)), "key={key}");
        assert_eq!(
            karaoke_song_key("Hello World", "Artist"),
            karaoke_song_key("hello world", "ARTIST")
        );
        assert_ne!(karaoke_song_key("晴天", "周杰伦"), karaoke_song_key("七里香", "周杰伦"));
        assert_eq!(karaoke_song_key("晴天", "周杰伦 / 方文山"), karaoke_song_key("晴天", "周杰伦"));

        assert_eq!(karaoke_stem_key(&key, 267_000), format!("{key}_268"));
        assert_eq!(karaoke_stem_key(&key, 268_000), format!("{key}_268"));
        assert_eq!(karaoke_stem_key(&key, 269_000), format!("{key}_270"));
        assert_eq!(karaoke_stem_key(&key, 270_000), format!("{key}_270"));
        assert_ne!(karaoke_stem_key(&key, 268_000), karaoke_stem_key(&key, 269_000));

        assert_eq!(karaoke_grade(100.0), "SSS");
        assert_eq!(karaoke_grade(92.0), "SSS");
        assert_eq!(karaoke_grade(91.99), "SS");
        assert_eq!(karaoke_grade(85.0), "SS");
        assert_eq!(karaoke_grade(75.0), "S");
        assert_eq!(karaoke_grade(60.0), "A");
        assert_eq!(karaoke_grade(59.99), "B");
        assert_eq!(karaoke_grade(0.0), "B");
    }

    #[test]
    fn bluetooth_monitor_slider_and_profile_key_helpers() {
        assert!(is_bluetooth_output("AirPods Pro"));
        assert!(is_bluetooth_output("WH-1000XM5"));
        assert!(is_bluetooth_output("蓝牙耳机"));
        assert!(is_bluetooth_output("Hands-Free AG Audio"));
        assert!(!is_bluetooth_output("Speakers (Realtek USB Audio)"));
        assert!(!is_bluetooth_output("Headphones"));
        assert!(is_likely_speaker_output("扬声器 (Senary Audio)"));
        assert!(is_likely_speaker_output("漫步者n300 (Senary Audio)"));
        assert!(is_likely_speaker_output("G7u (NVIDIA High Definition Audio)"));
        assert!(!is_likely_speaker_output("Headphones (USB Audio)"));
        assert!(!is_likely_speaker_output("有线耳机 (Senary Audio)"));
        assert_eq!(profile_key_for_device("  "), "windows-default");
        assert_eq!(profile_key_for_device("AirPods Pro"), "windows-airpods_pro");
        assert_eq!(profile_key_for_device("USB 声卡"), "windows-usb_声卡");

        assert_eq!(monitor_slider_to_gain(0.0), 0.0);
        assert_eq!(monitor_slider_to_gain(2.0), 2.0);
        assert_eq!(monitor_slider_to_gain(4.0), 8.0);
        assert_eq!(monitor_slider_to_gain(6.0), 24.0);
        assert_eq!(monitor_gain_to_slider(0.0), 0.0);
        assert_eq!(monitor_gain_to_slider(2.0), 2.0);
        assert_eq!(monitor_gain_to_slider(8.0), 4.0);
        assert_eq!(monitor_gain_to_slider(24.0), 6.0);

        let mut last = -1.0f32;
        for percent in 0..=2400 {
            let gain = percent as f32 / 100.0;
            let position = monitor_gain_to_slider(gain);
            assert!(position > last, "monotonic at gain={gain} pos={position}");
            assert!((0.0..=6.0).contains(&position), "pos={position}");
            last = position;
            assert!(
                (monitor_slider_to_gain(position) - gain).abs() < 1e-5,
                "roundtrip gain={gain} pos={position}"
            );
        }
        assert_eq!(last, 6.0);
        for profile in [MonitorPreset::Dry, MonitorPreset::Ktv, MonitorPreset::Studio, MonitorPreset::Hall] {
            assert_eq!(MonitorPreset::from_i32(profile.index()), profile);
            assert!(!profile.label().is_empty());
        }
        assert_eq!(MonitorPreset::from_i32(99), MonitorPreset::Dry);
    }

    #[test]
    fn sharing_retry_only_retries_windows_lock_errors() {
        let mut attempts = 0;
        let result = retry_sharing(|| {
            attempts += 1;
            if attempts == 1 { Err(std::io::Error::from_raw_os_error(32)) } else { Ok(42) }
        });
        assert_eq!(result.unwrap(), 42);
        let _: std::io::Result<()> = retry_sharing(|| { attempts += 1; Err(std::io::Error::from_raw_os_error(5)) });
        assert_eq!(attempts, 3);
    }

    #[test]
    fn server_config_defaults_serialization_and_model_mapping() {
        let defaults = KaraokeServerConfig::default();
        assert!(!defaults.is_configured());
        assert!(defaults.is_karaoke_ready());
        assert!(defaults.use_local_ai_compute);
        assert!(!defaults.cloud_ai_explicit);
        assert!(defaults.use_pymss_gpu);
        assert_eq!(defaults.pymss_model, "BS_ROFORMER_HYPERACE_V2");
        assert_eq!(defaults.monitor_gain, 0.75);
        assert_eq!(defaults.monitor_preset, 0);
        assert_eq!(defaults.singing_acc_gain, 0.80);
        assert_eq!(defaults.resolved_pymss_model(), KaraokePymssModel::BsRoformerHyperAceV2);
        assert_eq!(KaraokePymssModel::BsRoformerHyperAceV2.catalog_name(), "bs_roformer_voc_hyperacev2");
        assert_eq!(KaraokePymssModel::BsRoformerHyperAceV2.mode(), "standard_2stem");
        assert_eq!(KaraokePymssModel::BsRoformerHyperAceV2.short_label(), "HyperACE v2");
        assert_eq!(
            KaraokePymssModel::DualityKara2.catalog_name(),
            "mel_band_roformer_duality_kara2_student"
        );
        assert_eq!(KaraokePymssModel::DualityKara2.mode(), "kara2_keep_backing");
        assert_eq!(KaraokePymssModel::DualityKara2.short_label(), "Duality Kara2");
        for raw in [
            "DUALITY_KARA2",
            "DualityKara2",
            "mel_band_roformer_duality_kara2_student",
            "duality-kara2",
        ] {
            assert_eq!(KaraokePymssModel::from_str_or_default(raw), KaraokePymssModel::DualityKara2);
        }
        for raw in ["BS_ROFORMER_HYPERACE_V2", "bs_roformer_voc_hyperacev2", "unknown", ""] {
            assert_eq!(KaraokePymssModel::from_str_or_default(raw), KaraokePymssModel::BsRoformerHyperAceV2);
        }

        let legacy: KaraokeServerConfig =
            serde_json::from_str(r#"{"serverUrl":"https://karaoke.example.com","apiToken":"secret"}"#).unwrap();
        assert_eq!(legacy.server_url, "https://karaoke.example.com");
        assert_eq!(legacy.api_token, "secret");
        assert!(legacy.use_local_ai_compute);
        assert!(legacy.is_configured());
        assert_eq!(legacy.monitor_gain, 0.75);

        let cfg = KaraokeServerConfig {
            server_url: "https://karaoke.example.com".into(),
            api_token: "secret".into(),
            use_local_ai_compute: false,
            cloud_ai_explicit: true,
            auto_upload_local_stems: true,
            pymss_model: "DUALITY_KARA2".into(),
            monitor_gain: 12.0,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&cfg).unwrap();
        for key in [
            "serverUrl",
            "apiToken",
            "useLocalAiCompute",
            "cloudAiExplicit",
            "autoUploadLocalStems",
            "usePymssGpu",
            "pymssModel",
            "monitorEnabled",
            "monitorGain",
            "monitorPreset",
            "singingAccGain",
        ] {
            assert!(encoded.contains(key), "missing {key} in {encoded}");
        }
        let decoded: KaraokeServerConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, cfg);
        assert_eq!(decoded.resolved_pymss_model(), KaraokePymssModel::DualityKara2);

        let rtc = KaraokeServerConfig { use_local_ai_compute: false, cloud_ai_explicit: true, ..Default::default() };
        assert!(!rtc.is_karaoke_ready());
        // Legacy desktop config JSON with unknown monitorReverbWet still parses.
        let desktop: KaraokeServerConfig = serde_json::from_str(
            r#"{"serverUrl":"https://karaoke.clioc.top","apiToken":"t","monitorGain":8.0,"monitorReverbWet":0.18,"monitorPreset":1,"singingAccGain":0.8}"#,
        )
        .unwrap();
        assert_eq!(desktop.monitor_gain, 8.0);
        assert_eq!(desktop.monitor_preset, 1);
        assert!(desktop.use_pymss_gpu);
    }

    #[test]
    fn flexible_bool_json_compatibility() {
        for (raw, expected) in [("true", true), ("false", false), ("1", true), ("0", false), ("\"true\"", true), ("\"0\"", false)] {
            let record: KaraokeRecord = serde_json::from_value(serde_json::json!({
                "record_id": "r1", "song_key": "k", "title": "t", "artist": "a",
                "total_score": 90.0, "pitch_score": 90.0, "rhythm_score": 90.0,
                "grade": "SS", "duration_ms": 1000, "sung_at": 1, "updated_at": 2,
                "deleted": serde_json::from_str::<serde_json::Value>(raw).unwrap()
            }))
            .unwrap();
            assert_eq!(record.deleted, expected, "raw={raw}");
            assert_eq!(record.device_os, "windows");
            assert_eq!(record.local_audio_path, None);
        }
        for (raw, expected) in [("true", true), ("false", false), ("1", true), ("0", false), ("\"1\"", true), ("\"false\"", false)] {
            let item: KaraokePlaylistItem = serde_json::from_value(serde_json::json!({
                "song_key": "s1", "stem_key": "s1_268", "title": "晴天", "artist": "周杰伦",
                "deleted": serde_json::from_str::<serde_json::Value>(raw).unwrap(),
                "stem_ready": serde_json::from_str::<serde_json::Value>(raw).unwrap()
            }))
            .unwrap();
            assert_eq!(item.deleted, expected, "raw={raw}");
            assert_eq!(item.stem_ready, expected, "raw={raw}");
            assert_eq!(item.track_json, "{}");
        }
        let item = KaraokePlaylistItem {
            deleted: true,
            stem_ready: true,
            ..Default::default()
        };
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value["deleted"], serde_json::json!(true));
        assert_eq!(value["stem_ready"], serde_json::json!(true));
    }

    fn sample_record(record_id: &str, song_key: &str, sung_at: u64, audio: Option<&str>) -> KaraokeRecord {
        KaraokeRecord {
            record_id: record_id.into(),
            song_key: song_key.into(),
            title: "晴天".into(),
            artist: "周杰伦".into(),
            album: "叶惠美".into(),
            total_score: 95.0,
            pitch_score: 96.0,
            rhythm_score: 93.0,
            grade: "SSS".into(),
            duration_ms: 269_000,
            device_name: "PC".into(),
            device_os: "windows".into(),
            sung_at,
            updated_at: sung_at,
            deleted: false,
            local_audio_path: audio.map(str::to_string),
        }
    }

    fn sample_item(song_key: &str, added_at: u64, updated_at: u64) -> KaraokePlaylistItem {
        KaraokePlaylistItem {
            song_key: song_key.into(),
            stem_key: format!("{song_key}_268"),
            title: "晴天".into(),
            artist: "周杰伦".into(),
            album: "叶惠美".into(),
            added_at,
            updated_at,
            ..Default::default()
        }
    }

    #[test]
    fn store_persists_config_records_latency_and_cleans_audio() {
        let dir = temp_dir("store");
        let store = KaraokeLocalStore::new(&dir);
        assert!(!store.load_config().is_configured());

        let mut config = KaraokeServerConfig {
            server_url: "http://127.0.0.1:8080".into(),
            api_token: "secret".into(),
            ..Default::default()
        };
        store.save_config(&config);
        assert_eq!(KaraokeLocalStore::new(&dir).load_config(), config);
        assert!(store.load_config().is_configured());
        config.monitor_gain = 8.0;
        store.save_config(&config);
        assert_eq!(store.load_config().monitor_gain, 8.0);

        assert!(store.works_dir().is_dir());
        let audio_file = store.works_dir().join("rec-1.wav");
        fs::write(&audio_file, b"audio").unwrap();
        let record = sample_record("rec-1", "songkey", 1000, Some(audio_file.to_str().unwrap()));
        store.save_record(record.clone());
        store.save_record(sample_record("rec-2", "other", 2000, None));
        assert_eq!(
            store.list_records(None).iter().map(|r| r.record_id.as_str()).collect::<Vec<_>>(),
            vec!["rec-2", "rec-1"]
        );
        assert_eq!(
            store.list_records(Some("songkey")).iter().map(|r| r.record_id.as_str()).collect::<Vec<_>>(),
            vec!["rec-1"]
        );
        assert!(audio_file.exists());
        store.delete_record("rec-1");
        assert!(!audio_file.exists(), "tombstoned record audio should be removed");
        assert_eq!(
            KaraokeLocalStore::new(&dir).list_records(None).iter().map(|r| r.record_id.as_str()).collect::<Vec<_>>(),
            vec!["rec-2"]
        );
        // Tombstone remains on disk for server sync.
        let raw = fs::read_to_string(dir.join("karaoke-records.json")).unwrap();
        assert!(raw.contains("\"deleted\": true"), "raw={raw}");

        // Replacing a record with a different audio path cleans up the old unreferenced file.
        let old_audio = store.works_dir().join("old.wav");
        let new_audio = store.works_dir().join("new.wav");
        fs::write(&old_audio, b"old").unwrap();
        fs::write(&new_audio, b"new").unwrap();
        store.save_record(sample_record("rec-3", "songkey", 3000, Some(old_audio.to_str().unwrap())));
        store.save_record(sample_record("rec-3", "songkey", 3000, Some(new_audio.to_str().unwrap())));
        assert!(!old_audio.exists());
        assert!(new_audio.exists());

        assert_eq!(store.get_latency("windows-airpods_pro"), None);
        let profile = LatencyProfile {
            profile_key: "windows-airpods_pro".into(),
            device_os: "windows".into(),
            device_name: "AirPods Pro".into(),
            transport: "bluetooth".into(),
            latency_ms: 165,
            calibrated_by: "user".into(),
            updated_at: 5000,
        };
        store.save_latency(profile.clone());
        assert_eq!(KaraokeLocalStore::new(&dir).get_latency("windows-airpods_pro"), Some(profile));
        assert_eq!(store.list_latency_profiles().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn playlist_store_tombstones_and_last_write_wins_merge() {
        let dir = temp_dir("playlist");
        let store = KaraokeLocalStore::new(&dir);
        assert!(store.list_playlist().is_empty());

        let first = sample_item("songA", 100, 100);
        let second = sample_item("songB", 200, 200);
        store.add_to_playlist(first.clone());
        store.add_to_playlist(second.clone());
        assert_eq!(
            KaraokeLocalStore::new(&dir).list_playlist().iter().map(|i| i.song_key.as_str()).collect::<Vec<_>>(),
            vec!["songB", "songA"]
        );
        store.add_to_playlist(KaraokePlaylistItem { title: "晴天(live)".into(), updated_at: 300, ..first.clone() });
        assert_eq!(
            store.list_playlist().iter().find(|i| i.song_key == "songA").unwrap().title,
            "晴天(live)"
        );

        let same_time = sample_item("songD", 400, 500);
        store.add_to_playlist(same_time.clone());
        let merged = store.merge_remote_playlist(vec![
            KaraokePlaylistItem { title: "旧远端".into(), updated_at: 150, ..second.clone() },
            KaraokePlaylistItem { title: "远端晴天".into(), updated_at: 400, stem_ready: true, ..first.clone() },
            KaraokePlaylistItem { stem_ready: true, ..same_time.clone() },
            KaraokePlaylistItem { stem_ready: true, ..sample_item("songC", 50, 50) },
        ]);
        assert_eq!(
            merged.iter().map(|i| i.song_key.as_str()).collect::<Vec<_>>(),
            vec!["songD", "songB", "songA", "songC"]
        );
        let song_a = merged.iter().find(|i| i.song_key == "songA").unwrap();
        assert_eq!(song_a.title, "远端晴天");
        assert!(song_a.stem_ready);
        assert!(merged.iter().find(|i| i.song_key == "songD").unwrap().stem_ready);
        assert_eq!(merged.iter().find(|i| i.song_key == "songB").unwrap().title, "晴天");
        assert!(merged.iter().find(|i| i.song_key == "songC").unwrap().stem_ready);
        assert_eq!(
            store.list_playlist().iter().map(|i| i.song_key.as_str()).collect::<Vec<_>>(),
            merged.iter().map(|i| i.song_key.as_str()).collect::<Vec<_>>()
        );

        store.remove_from_playlist("songB");
        assert!(store.list_playlist().iter().all(|i| i.song_key != "songB"));
        // A stale remote resurrect attempt loses against the local tombstone.
        let after_stale = store.merge_remote_playlist(vec![
            KaraokePlaylistItem { title: "不应复活".into(), updated_at: 250, ..second.clone() },
        ]);
        assert!(after_stale.iter().all(|i| i.song_key != "songB"));
        // A newer remote tombstone removes the local row.
        let after_tombstone = store.merge_remote_playlist(vec![
            KaraokePlaylistItem { deleted: true, updated_at: 9_999, ..first.clone() },
        ]);
        assert!(after_tombstone.iter().all(|i| i.song_key != "songA"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stem_cache_validation_purge_and_prune() {
        let dir = temp_dir("stems");
        let store = KaraokeLocalStore::new(&dir);
        let missing = store.stem_cache_dir("missing_1");
        fs::write(missing.join("acc.pcm"), b"x").unwrap();
        let local = store.stem_cache_dir("local_1");
        fs::write(local.join("acc.pcm"), b"x").unwrap();
        fs::write(local.join("source.txt"), b"local").unwrap();
        let offline = store.stem_cache_dir("offline_1");
        fs::write(offline.join("source.txt"), b"offline").unwrap();
        let cloud = store.stem_cache_dir("cloud_1");
        fs::write(cloud.join("acc.pcm"), b"x").unwrap();
        fs::write(cloud.join("source.txt"), b"cloud_ai").unwrap();
        let local_ai = store.stem_cache_dir("localai_1");
        fs::write(local_ai.join("source.txt"), b" local_ai\n").unwrap();
        fs::write(local_ai.join("model.txt"), "Inst_Main").unwrap();
        fs::write(local_ai.join("acc.pcm"), [0; 16]).unwrap();
        fs::write(local_ai.join("voc.pcm"), [0; 16]).unwrap();
        fs::write(local_ai.join("pitch.json"), br#"{"version":5,"sample_rate":44100,"hop_ms":20,"bars":[]}"#).unwrap();
        assert!(store.is_valid_ai_stem_cache("localai_1"));
        assert!(!store.is_valid_ai_stem_cache("cloud_1"), "missing required files");
        assert!(!store.is_valid_ai_stem_cache("local_1"), "non-AI source");
        assert!(!store.is_valid_ai_stem_cache("absent"));

        assert_eq!(store.purge_non_ai_stem_caches(), 3);
        assert!(!missing.exists());
        assert!(!local.exists());
        assert!(!offline.exists());
        assert!(cloud.join("acc.pcm").exists());
        assert!(local_ai.join("source.txt").exists());

        let stale = store.stem_cache_dir("stale_1");
        fs::write(stale.join("acc.pcm"), b"x").unwrap();
        store.save_config(&KaraokeServerConfig { use_local_ai_compute: true, ..Default::default() });
        assert!(!stale.exists());
        assert!(cloud.join("acc.pcm").exists());

        store.delete_stem_cache("cloud_1");
        assert!(!cloud.exists());
        store.delete_stem_cache("localai_1");

        // prune_stems_cache removes oldest first but keeps protected keys.
        let keep = store.stem_cache_dir("keep_1");
        fs::write(keep.join("voc.pcm"), vec![0u8; 100]).unwrap();
        let drop_me = store.stem_cache_dir("drop_1");
        fs::write(drop_me.join("voc.pcm"), vec![0u8; 100]).unwrap();
        let freed = store.prune_stems_cache(0, ["keep_1"]);
        assert_eq!(freed, 100);
        assert!(keep.exists());
        assert!(!drop_me.exists());
        let freed = store.prune_stems_cache(0, Vec::<String>::new());
        assert_eq!(freed, 100);
        assert!(!keep.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_compose_config_and_pymss_addon_fallback() {
        let base = temp_dir("legacy");
        let rust_root = base.join("rust-v1").join("karaoke");
        let legacy_root = base.join("compose-v1").join("karaoke");
        fs::create_dir_all(&legacy_root).unwrap();
        fs::write(
            legacy_root.join("karaoke-config.json"),
            r#"{"serverUrl":"http://127.0.0.1:9","apiToken":"secret","useLocalAiCompute":false}"#,
        )
        .unwrap();

        let store = KaraokeLocalStore::new(&rust_root);
        let migrated = store.load_config();
        assert!(migrated.use_local_ai_compute, "legacy false without explicit choice migrates to local");
        assert!(!migrated.cloud_ai_explicit);
        assert!(migrated.is_karaoke_ready());
        assert!(rust_root.join("karaoke-config.json").exists(), "legacy config is copied into rust root");

        let explicit = KaraokeServerConfig {
            server_url: "http://127.0.0.1:9".into(),
            api_token: "secret".into(),
            use_local_ai_compute: false,
            cloud_ai_explicit: true,
            ..Default::default()
        };
        store.save_config(&explicit);
        let reloaded = KaraokeLocalStore::new(&rust_root).load_config();
        assert!(!reloaded.use_local_ai_compute);
        assert!(reloaded.cloud_ai_explicit);
        assert!(reloaded.is_karaoke_ready());

        // Legacy config file with explicit false is preserved too.
        let base2 = temp_dir("legacy-explicit");
        let rust_root2 = base2.join("rust-v1").join("karaoke");
        let legacy_root2 = base2.join("compose-v1").join("karaoke");
        fs::create_dir_all(&legacy_root2).unwrap();
        fs::write(
            legacy_root2.join("karaoke-config.json"),
            r#"{"serverUrl":"u","apiToken":"t","useLocalAiCompute":false,"cloudAiExplicit":true}"#,
        )
        .unwrap();
        let explicit2 = KaraokeLocalStore::new(&rust_root2).load_config();
        assert!(!explicit2.use_local_ai_compute);
        assert!(explicit2.cloud_ai_explicit);

        // pymss addon dir prefers primary, falls back to installed compose-v1 copy.
        let primary = rust_root.join("addons").join("pymss");
        let legacy_addon = legacy_root.join("addons").join("pymss");
        assert_eq!(resolve_pymss_addon_dir(&rust_root), primary);
        fs::create_dir_all(&legacy_addon).unwrap();
        assert_eq!(resolve_pymss_addon_dir(&rust_root), legacy_addon);
        assert_eq!(store.pymss_addon_dir(), legacy_addon);
        fs::create_dir_all(&primary).unwrap();
        assert_eq!(resolve_pymss_addon_dir(&rust_root), primary);
        assert_eq!(store.resolve_pymss_addon_dir(), primary);

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&base2);
    }

    #[test]
    fn yin_detects_standard_pitches() {
        let detector = YinPitchDetector::default();
        let a4 = detector.detect_midi(&sine(440.0, 2048, 0.5));
        assert!(a4.is_some());
        assert!((a4.unwrap() - 69.0).abs() < 0.3, "a4={a4:?}");
        let c4 = detector.detect_midi(&sine(261.63, 2048, 0.5));
        assert!(c4.is_some());
        assert!((c4.unwrap() - 60.0).abs() < 0.3, "c4={c4:?}");
        assert_eq!(detector.detect_midi(&vec![0.0f32; 2048]), None);
        assert_eq!(detector.detect_midi(&[0.1f32; 1024]), None);
    }

    #[test]
    fn pitch_v2_segmenter_filters_and_smooths() {
        // Vibrato around 60 with amplitude 0.3 stays in one integer-MIDI bar.
        let vibrato_midi: Vec<Option<f32>> = (0..20)
            .map(|i| Some(60.0 + 0.3 * (i as f32 * 0.9).sin()))
            .collect();
        let vibrato_rms = vec![0.1f32; 20];
        let vibrato_bars = segment_pitch_frames_to_bars(&vibrato_midi, &vibrato_rms, 20, 3, 140);
        assert_eq!(vibrato_bars.len(), 1);
        assert_eq!(vibrato_bars[0].midi, 60.0);
        assert_eq!(vibrato_bars[0].start_ms, 0);
        assert_eq!(vibrato_bars[0].end_ms, 400);

        // Four-frame (80 ms) excursion to 67 is shorter than 140 ms and dropped.
        let mut spike_midi: Vec<Option<f32>> = vec![Some(60.0); 40];
        for slot in spike_midi.iter_mut().take(12).skip(8) {
            *slot = Some(67.0);
        }
        let spike_rms = vec![0.1f32; 40];
        let spike_bars = segment_pitch_frames_to_bars(&spike_midi, &spike_rms, 20, 3, 140);
        assert!(spike_bars.iter().all(|bar| bar.midi == 60.0), "bars={spike_bars:?}");

        // Two same-note runs separated by an 80 ms gap merge.
        let gap_midi: Vec<Option<f32>> = (0..34)
            .map(|i| if (15..=18).contains(&i) { None } else { Some(60.0) })
            .collect();
        let gap_rms = vec![0.1f32; 34];
        let gap_bars = segment_pitch_frames_to_bars(&gap_midi, &gap_rms, 20, 3, 140);
        assert_eq!(gap_bars.len(), 1, "bars={gap_bars:?}");
        assert_eq!(gap_bars[0].midi, 60.0);
        assert_eq!(gap_bars[0].start_ms, 0);
        assert_eq!(gap_bars[0].end_ms, 680);

        // Quiet bleed below adaptive RMS gate produces no bars.
        let bleed_bars =
            segment_pitch_frames_to_bars(&vec![Some(60.0); 20], &vec![0.005f32; 20], 20, 3, 140);
        assert!(bleed_bars.is_empty(), "bars={bleed_bars:?}");
    }

    #[test]
    fn smooth_pitch_track_upgrades_legacy_v1() {
        let legacy = PitchTrack {
            version: 1,
            bars: vec![
                PitchBar { start_ms: 0, end_ms: 60, midi: 59.7 },
                PitchBar { start_ms: 80, end_ms: 180, midi: 60.2 },
                PitchBar { start_ms: 260, end_ms: 420, midi: 64.6 },
                PitchBar { start_ms: 500, end_ms: 560, midi: 70.2 },
            ],
            ..Default::default()
        };
        let smoothed = smooth_pitch_track(legacy);
        assert_eq!(smoothed.version, 2);
        assert_eq!(
            smoothed.bars,
            vec![
                PitchBar { start_ms: 0, end_ms: 180, midi: 60.0 },
                PitchBar { start_ms: 260, end_ms: 420, midi: 65.0 },
            ]
        );
        let already_v2 = PitchTrack {
            version: 2,
            bars: vec![PitchBar { start_ms: 0, end_ms: 200, midi: 60.4 }],
            ..Default::default()
        };
        assert_eq!(smooth_pitch_track(already_v2.clone()), already_v2);
    }

    #[test]
    fn extract_local_pitch_track_finds_sustained_note() {
        let dir = temp_dir("pitch");
        let samples = sine(440.0, 22_050, 0.4);
        let mono = dir.join("vocal_mono.f32");
        write_mono_f32(&mono, &samples);
        let track = extract_local_pitch_track(&mono, 1, None).unwrap();
        assert_eq!(track.version, 2);
        assert_eq!(track.sample_rate, 44_100);
        assert_eq!(track.hop_ms, 20);
        assert!(!track.bars.is_empty(), "expected at least one pitch bar");
        let bar = track
            .bars
            .iter()
            .max_by_key(|bar| bar.end_ms - bar.start_ms)
            .unwrap();
        assert!((bar.midi - 69.0).abs() < 0.3, "midi={}", bar.midi);
        assert!(bar.end_ms - bar.start_ms >= 80);

        // Stereo vocal with backing track runs Goertzel bleed rejection and marks version 4.
        let stereo = dir.join("vocal_stereo.f32");
        let acc = dir.join("acc.f32");
        let silence = vec![0.0f32; samples.len()];
        write_stereo_f32(&stereo, &samples, &samples);
        write_stereo_f32(&acc, &silence, &silence);
        let track_v4 = extract_local_pitch_track(&stereo, 2, Some(&acc)).unwrap();
        assert_eq!(track_v4.version, 4);
        assert!(!track_v4.bars.is_empty(), "expected pitch bars after bleed filter");

        assert!(extract_local_pitch_track(&mono, 3, None).is_err());
        assert!(extract_local_pitch_track(&mono, 1, Some(&acc)).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scorer_folds_octaves_and_accumulates_scores() {
        let bars = vec![PitchBar { start_ms: 0, end_ms: 2000, midi: 69.0 }];
        let mut scorer = KaraokeScorer::new(bars);
        let mut last = None;
        for i in 0..20 {
            let result = scorer.evaluate_frame(i * 100, Some(57.0)); // A3 against A4 reference
            assert_eq!(result.verdict, Some(PitchVerdict::Perfect));
            last = Some(result);
        }
        let last = last.unwrap();
        assert_eq!(last.semitones_off, Some(0.0));
        assert_eq!(last.combo, 20);
        let summary = scorer.summary();
        assert!((summary.pitch_score - 100.0).abs() < 0.001);
        assert!((summary.rhythm_score - 100.0).abs() < 0.001);
        assert!(summary.total_score >= 92.0);
        assert_eq!(summary.grade, "SSS");
        assert_eq!(scorer.finish_line(0, 2000), Some("SSS"));

        let mut octave_up = KaraokeScorer::new(vec![PitchBar { start_ms: 0, end_ms: 1000, midi: 60.0 }]);
        assert_eq!(octave_up.evaluate_frame(0, Some(72.0)).verdict, Some(PitchVerdict::Perfect));

        let mut mixed = KaraokeScorer::new(vec![PitchBar { start_ms: 0, end_ms: 1000, midi: 60.0 }]);
        assert_eq!(mixed.evaluate_frame(0, Some(60.0)).verdict, Some(PitchVerdict::Perfect));
        let good = mixed.evaluate_frame(100, Some(61.2));
        assert_eq!(good.verdict, Some(PitchVerdict::Good));
        assert!(good.rhythm_hit);
        assert_eq!(mixed.evaluate_frame(200, Some(63.0)).verdict, Some(PitchVerdict::Miss));
        let silence = mixed.evaluate_frame(300, None);
        assert_eq!(silence.verdict, Some(PitchVerdict::Miss));
        assert_eq!(silence.combo, 0);
        assert_eq!(silence.target_midi, Some(60.0));
        assert_eq!(silence.semitones_off, None);
        assert_eq!(mixed.finish_line(5000, 6000), None);
        assert!(mixed.summary().total_score < 100.0);
        // Outside any bar: no verdict and no frame recorded.
        let outside = mixed.evaluate_frame(5000, Some(60.0));
        assert_eq!(outside.verdict, None);
        assert_eq!(outside.target_midi, None);

        let empty = KaraokeScorer::new(Vec::new()).summary();
        assert_eq!(empty.total_score, 0.0);
        assert_eq!(empty.grade, "B");
    }

    #[test]
    fn scorer_honors_semitone_offset_and_rewinds() {
        let mut scorer = KaraokeScorer::new(vec![PitchBar { start_ms: 0, end_ms: 1000, midi: 69.0 }]);
        scorer.set_semitone_offset(-2);
        let hit = scorer.evaluate_frame(200, Some(67.0));
        assert_eq!(hit.target_midi, Some(67.0));
        assert_eq!(hit.verdict, Some(PitchVerdict::Perfect));

        let mut scorer = KaraokeScorer::new(vec![PitchBar { start_ms: 0, end_ms: 2000, midi: 69.0 }]);
        for position in [0u64, 100, 200] {
            assert_eq!(scorer.evaluate_frame(position, Some(69.0)).verdict, Some(PitchVerdict::Perfect));
        }
        assert_eq!(scorer.evaluate_frame(300, Some(75.0)).verdict, Some(PitchVerdict::Miss));
        assert_eq!(scorer.evaluate_frame(400, Some(69.0)).combo, 1);
        assert_eq!(scorer.evaluate_frame(500, Some(69.0)).combo, 2);
        scorer.rewind_to(300);
        assert_eq!(scorer.evaluate_frame(300, Some(69.0)).combo, 4);

        let mut fresh = KaraokeScorer::new(vec![PitchBar { start_ms: 0, end_ms: 2000, midi: 69.0 }]);
        for position in [0u64, 100, 200] {
            fresh.evaluate_frame(position, Some(69.0));
        }
        assert_eq!(fresh.evaluate_frame(300, Some(75.0)).verdict, Some(PitchVerdict::Miss));
        fresh.rewind_to(400);
        assert_eq!(fresh.evaluate_frame(400, Some(69.0)).combo, 1);
        fresh.rewind_to(300);
        assert_eq!(fresh.evaluate_frame(300, Some(69.0)).combo, 4);
        assert!((fresh.summary().pitch_score - 100.0).abs() < 0.001);
    }

    #[test]
    fn mid_side_separation_reconstructs_input() {
        let dir = temp_dir("midside");
        let frames = 6000usize; // crosses the 4096-frame streaming chunk boundary
        let left: Vec<f32> = (0..frames)
            .map(|i| {
                let t = i as f64 / 44100.0;
                (0.4 * (TAU as f64 * 440.0 * t).sin() + 0.2 * (TAU as f64 * 100.0 * t).sin()) as f32
            })
            .collect();
        let right: Vec<f32> = (0..frames)
            .map(|i| {
                let t = i as f64 / 44100.0;
                (0.4 * (TAU as f64 * 440.0 * t).sin() - 0.15 * (TAU as f64 * 100.0 * t).sin()) as f32
            })
            .collect();
        let input = dir.join("input.f32");
        write_stereo_f32(&input, &left, &right);
        let acc = dir.join("acc.f32");
        let voc = dir.join("voc.f32");
        separate_mid_side_pcm(&input, &acc, &voc).unwrap();

        let original = read_all_floats(&input);
        let acc_floats = read_all_floats(&acc);
        let voc_floats = read_all_floats(&voc);
        assert_eq!(original.len(), acc_floats.len());
        assert_eq!(original.len(), voc_floats.len());
        for i in 0..original.len() {
            assert!(
                (original[i] - (acc_floats[i] + voc_floats[i])).abs() < 1e-5,
                "sample {i}: {} vs {} + {}",
                original[i],
                acc_floats[i],
                voc_floats[i]
            );
        }
        for frame in 0..frames {
            assert!((voc_floats[frame * 2] - voc_floats[frame * 2 + 1]).abs() < 1e-6);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mix_karaoke_to_wav_writes_valid_wav_and_matches_native_offset_sign() {
        let dir = temp_dir("mix");
        let frames = 6000usize;
        let acc = dir.join("acc.f32");
        let rec = dir.join("rec.f32");
        write_stereo_f32(&acc, &vec![0.0f32; frames], &vec![0.0f32; frames]);
        write_mono_f32(&rec, &vec![0.5f32; frames]);

        // Valid 44.1 kHz 16-bit stereo WAV header with reverb.
        let wav = dir.join("mix.wav");
        mix_karaoke_to_wav(&acc, &rec, &wav, 0.85, 1.0, 50, ReverbPreset::Ktv).unwrap();
        let bytes = retry_sharing(|| fs::read(&wav)).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(bytes.len(), 44 + frames * 4);
        assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 1); // PCM
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 2); // stereo
        assert_eq!(u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]), 44100);
        assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 16);
        assert_eq!(
            u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize,
            frames * 4
        );
        assert!(bytes[44..].chunks_exact(2).any(|c| i16::from_le_bytes([c[0], c[1]]) != 0));

        // Positive offset_ms delays the recorded vocal (rec_idx = frame_idx - offset_frames).
        let delayed = dir.join("delayed.wav");
        mix_karaoke_to_wav(&acc, &rec, &delayed, 1.0, 1.0, 50, ReverbPreset::Original).unwrap();
        let delayed_bytes = retry_sharing(|| fs::read(&delayed)).unwrap();
        let sample_at = |offset: usize| -> i16 {
            let pos = 44 + offset * 4;
            i16::from_le_bytes([delayed_bytes[pos], delayed_bytes[pos + 1]])
        };
        let offset_frames = 2205usize; // 50 ms at 44.1 kHz
        assert_eq!(sample_at(0), 0);
        assert_eq!(sample_at(offset_frames - 1), 0);
        assert!(sample_at(offset_frames) > 8000, "got {}", sample_at(offset_frames));

        // Negative offset_ms advances the recorded vocal.
        let advanced = dir.join("advanced.wav");
        mix_karaoke_to_wav(&acc, &rec, &advanced, 1.0, 1.0, -50, ReverbPreset::Original).unwrap();
        let advanced_bytes = retry_sharing(|| fs::read(&advanced)).unwrap();
        let first = i16::from_le_bytes([advanced_bytes[44], advanced_bytes[45]]);
        assert!(first > 8000, "advanced first sample={first}");
        let tail_pos = 44 + (frames - offset_frames) * 4;
        let tail = i16::from_le_bytes([advanced_bytes[tail_pos], advanced_bytes[tail_pos + 1]]);
        assert_eq!(tail, 0, "recording exhausted after advancing past its end");

        // Original preset leaves a reverb-free signal untouched.
        let mut freeverb = Freeverb::new(44100, ReverbPreset::Original);
        let input = vec![0.25f32; 64];
        let mut output = vec![0.0f32; 64];
        freeverb.process_stream(&input, &mut output, ReverbPreset::Original);
        assert_eq!(output, input);
        let mut wet = vec![0.0f32; 64];
        let mut freeverb = Freeverb::new(44100, ReverbPreset::Ktv);
        freeverb.process_stream(&input, &mut wet, ReverbPreset::Ktv);
        assert!(wet.iter().all(|v| v.is_finite()));

        let _ = fs::remove_dir_all(&dir);
    }
}
