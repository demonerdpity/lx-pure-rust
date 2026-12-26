use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MusicSource {
    Wy,
    Tx,
    Kw,
    Kg,
    Mg,
    Soda,
    #[default]
    Local,
    Https,
}

#[allow(dead_code)]
impl MusicSource {
    pub fn code(&self) -> &'static str {
        match self {
            MusicSource::Wy => "wy",
            MusicSource::Tx => "tx",
            MusicSource::Kw => "kw",
            MusicSource::Kg => "kg",
            MusicSource::Mg => "mg",
            MusicSource::Soda => "soda",
            MusicSource::Local => "local",
            MusicSource::Https => "https",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "wy" => Some(MusicSource::Wy),
            "tx" | "qq" => Some(MusicSource::Tx),
            "kw" => Some(MusicSource::Kw),
            "kg" => Some(MusicSource::Kg),
            "mg" => Some(MusicSource::Mg),
            "soda" => Some(MusicSource::Soda),
            "local" => Some(MusicSource::Local),
            "https" => Some(MusicSource::Https),
            _ => None,
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            MusicSource::Wy => "网易云音乐",
            MusicSource::Tx => "QQ 音乐",
            MusicSource::Kw => "酷我音乐",
            MusicSource::Kg => "酷狗音乐",
            MusicSource::Mg => "咪咕音乐",
            MusicSource::Soda => "汽水音乐",
            MusicSource::Local => "本地音乐",
            MusicSource::Https => "网络歌单",
        }
    }

    pub fn short_badge(&self) -> &'static str {
        match self {
            MusicSource::Wy => "网易云",
            MusicSource::Tx => "QQ",
            MusicSource::Kw => "酷我",
            MusicSource::Kg => "酷狗",
            MusicSource::Mg => "咪咕",
            MusicSource::Soda => "汽水",
            MusicSource::Local => "本地",
            MusicSource::Https => "网络",
        }
    }

    pub fn platform_priority(&self) -> i32 {
        match self {
            MusicSource::Local | MusicSource::Https => 5,
            MusicSource::Wy => 4,
            MusicSource::Tx => 3,
            MusicSource::Kw => 2,
            MusicSource::Kg => 1,
            MusicSource::Mg => 0,
            MusicSource::Soda => -1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AudioQuality {
    Q128k,
    #[default]
    Q320k,
    Flac,
    Flac24,
}

#[allow(dead_code)]
impl AudioQuality {
    pub fn all() -> &'static [AudioQuality] {
        &[
            AudioQuality::Flac24,
            AudioQuality::Flac,
            AudioQuality::Q320k,
            AudioQuality::Q128k,
        ]
    }

    pub fn lx_type(self) -> &'static str {
        match self {
            AudioQuality::Q128k => "128k",
            AudioQuality::Q320k => "320k",
            AudioQuality::Flac => "flac",
            AudioQuality::Flac24 => "flac24bit",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AudioQuality::Q128k => "标准 128k",
            AudioQuality::Q320k => "高品质 320k",
            AudioQuality::Flac => "无损 FLAC",
            AudioQuality::Flac24 => "Hi-Res 无损",
        }
    }

    pub fn downloaded_label(self) -> &'static str {
        match self {
            AudioQuality::Q128k => "128k",
            AudioQuality::Q320k => "320k",
            AudioQuality::Flac => "FLAC",
            AudioQuality::Flac24 => "Hi-Res",
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            AudioQuality::Q128k => 1,
            AudioQuality::Q320k => 2,
            AudioQuality::Flac => 3,
            AudioQuality::Flac24 => 4,
        }
    }

    pub fn from_lx_type(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "128k" => AudioQuality::Q128k,
            "320k" => AudioQuality::Q320k,
            "flac" => AudioQuality::Flac,
            "flac24bit" | "hires" | "hi-res" => AudioQuality::Flac24,
            _ => AudioQuality::Q320k,
        }
    }

    /// Downward fallback chain starting from `preferred` down to `128k`.
    pub fn fallback_chain(preferred: AudioQuality) -> Vec<AudioQuality> {
        Self::all()
            .iter()
            .copied()
            .filter(|q| q.priority() <= preferred.priority())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct QualityInfo {
    #[serde(rename = "type")]
    pub kind: String,
    pub size: String,
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PlayMode {
    #[default]
    ListLoop,
    SingleLoop,
    Shuffle,
}

#[allow(dead_code)]
impl PlayMode {
    pub fn next(self) -> Self {
        match self {
            PlayMode::ListLoop => PlayMode::SingleLoop,
            PlayMode::SingleLoop => PlayMode::Shuffle,
            PlayMode::Shuffle => PlayMode::ListLoop,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PlayMode::ListLoop => "列表循环",
            PlayMode::SingleLoop => "单曲循环",
            PlayMode::Shuffle => "随机播放",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub source: MusicSource,
    pub duration_ms: u64,
    pub local_path: Option<String>,
    /// Cached local JPEG/PNG cover file path on disk.
    pub cover_path: Option<String>,
    /// Short codec label, e.g. `"FLAC"`, `"WAV"`, `"MP3"`.
    pub format_badge: Option<String>,
    // --- Online catalog metadata (backward-compatible via #[serde(default)]) ---
    pub songmid: String,
    pub cover_url: Option<String>,
    pub album_id: Option<String>,
    pub album_mid: Option<String>,
    pub hash: Option<String>,
    pub str_media_mid: Option<String>,
    pub song_id: Option<String>,
    pub qualities: Vec<QualityInfo>,
    /// Cross-platform alternate versions collected during aggregated search.
    pub alternates: Vec<Track>,
}

#[allow(dead_code)]
impl Track {
    pub fn format_duration(ms: u64) -> String {
        let total_secs = ms / 1000;
        format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
    }

    pub fn formatted_duration(&self) -> String {
        Self::format_duration(self.duration_ms)
    }

    pub fn is_online(&self) -> bool {
        self.local_path.is_none() && self.source != MusicSource::Local
    }

    /// Serializes this track into the exact LX Music `musicInfo` JSON shape expected
    /// by third-party custom JS source scripts (`Models.kt:105-180`).
    pub fn to_lx_music_info_json(&self) -> Value {
        let effective_qualities: Vec<QualityInfo> = if self.qualities.is_empty() {
            vec![
                QualityInfo { kind: "128k".into(), size: String::new(), hash: None },
                QualityInfo { kind: "320k".into(), size: String::new(), hash: None },
                QualityInfo { kind: "flac".into(), size: String::new(), hash: None },
            ]
        } else {
            self.qualities.clone()
        };

        let types_arr: Vec<Value> = effective_qualities
            .iter()
            .map(|q| {
                let mut m = Map::new();
                m.insert("type".into(), Value::String(q.kind.clone()));
                m.insert("size".into(), Value::String(q.size.clone()));
                if let Some(h) = q.hash.as_deref().filter(|s| !s.trim().is_empty()) {
                    m.insert("hash".into(), Value::String(h.to_string()));
                }
                Value::Object(m)
            })
            .collect();

        let mut types_obj = Map::new();
        for q in &effective_qualities {
            let mut m = Map::new();
            m.insert("size".into(), Value::String(q.size.clone()));
            if let Some(h) = q.hash.as_deref().filter(|s| !s.trim().is_empty()) {
                m.insert("hash".into(), Value::String(h.to_string()));
            }
            types_obj.insert(q.kind.clone(), Value::Object(m));
        }

        let songmid_value = if self.source == MusicSource::Wy {
            self.songmid
                .trim()
                .parse::<i64>()
                .map(|n| json!(n))
                .unwrap_or_else(|_| Value::String(self.songmid.clone()))
        } else {
            Value::String(self.songmid.clone())
        };

        let img = self.cover_url.clone().unwrap_or_default();
        let interval = if self.duration_ms > 0 {
            Value::String(self.formatted_duration())
        } else {
            Value::Null
        };

        let mut meta = Map::new();
        meta.insert("songId".into(), Value::String(self.songmid.clone()));
        meta.insert("albumName".into(), Value::String(self.album.clone()));
        meta.insert("picUrl".into(), Value::String(img.clone()));
        if let Some(h) = self.hash.as_deref().filter(|s| !s.trim().is_empty()) {
            meta.insert("hash".into(), Value::String(h.to_string()));
        }
        if let Some(m) = self.str_media_mid.as_deref().filter(|s| !s.trim().is_empty()) {
            meta.insert("strMediaMid".into(), Value::String(m.to_string()));
        }
        if let Some(a) = self.album_mid.as_deref().filter(|s| !s.trim().is_empty()) {
            meta.insert("albumMid".into(), Value::String(a.to_string()));
        }
        meta.insert("qualitys".into(), Value::Array(types_arr.clone()));
        meta.insert("_qualitys".into(), Value::Object(types_obj.clone()));

        let mut root = Map::new();
        root.insert("id".into(), Value::String(self.id.clone()));
        root.insert("name".into(), Value::String(self.title.clone()));
        root.insert("singer".into(), Value::String(self.artist.clone()));
        root.insert("albumName".into(), Value::String(self.album.clone()));
        root.insert("source".into(), Value::String(self.source.code().to_string()));
        root.insert("interval".into(), interval);
        root.insert("songmid".into(), songmid_value);
        root.insert("img".into(), Value::String(img));
        if let Some(a) = self.album_id.as_deref().filter(|s| !s.trim().is_empty()) {
            root.insert("albumId".into(), Value::String(a.to_string()));
        }
        if let Some(a) = self.album_mid.as_deref().filter(|s| !s.trim().is_empty()) {
            root.insert("albumMid".into(), Value::String(a.to_string()));
        }
        if let Some(h) = self.hash.as_deref().filter(|s| !s.trim().is_empty()) {
            root.insert("hash".into(), Value::String(h.to_string()));
        }
        if let Some(m) = self.str_media_mid.as_deref().filter(|s| !s.trim().is_empty()) {
            root.insert("strMediaMid".into(), Value::String(m.to_string()));
        }
        if let Some(s) = self.song_id.as_deref().filter(|s| !s.trim().is_empty()) {
            let val = s
                .trim()
                .parse::<i64>()
                .map(|n| json!(n))
                .unwrap_or_else(|_| Value::String(s.to_string()));
            root.insert("songId".into(), val);
        }
        root.insert("types".into(), Value::Array(types_arr));
        root.insert("_types".into(), Value::Object(types_obj));
        root.insert("meta".into(), Value::Object(meta));
        Value::Object(root)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistRecord {
    pub id: String,
    pub name: String,
    pub created_at_ms: u64,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryPlaylist {
    pub id: String,
    pub source: MusicSource,
    pub name: String,
    pub cover_url: Option<String>,
    pub creator: String,
    pub play_count: String,
    pub description: String,
    pub track_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaderboardItem {
    pub id: String,
    pub bang_id: String,
    pub source: MusicSource,
    pub name: String,
    pub subtitle: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistDetailResult {
    pub id: String,
    pub source: MusicSource,
    pub name: String,
    pub cover_url: Option<String>,
    pub creator: String,
    pub description: String,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricWord {
    pub start_ms: u64,
    pub duration_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricLine {
    pub time_ms: u64,
    pub text: String,
    pub translation: Option<String>,
    pub words: Vec<LyricWord>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ParsedLyrics {
    pub lines: Vec<LyricLine>,
    pub has_translation: bool,
}

impl ParsedLyrics {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Index of the latest line whose timestamp is at or before `position_ms`.
    pub fn active_index_at(&self, position_ms: u64) -> Option<usize> {
        self.lines.iter().rposition(|line| line.time_ms <= position_ms)
    }
}

/// Three vivid album-derived ambient colors (24-bit `0xRRGGBB`) inspired by Apple Music /
/// original LX Pure Desktop (`DesktopAmbientColorExtractor.kt`), tuned so white typography stays legible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbientColors {
    pub primary_rgb: u32,
    pub secondary_rgb: u32,
    #[serde(default = "default_ambient_accent")]
    pub accent_rgb: u32,
}

fn default_ambient_accent() -> u32 {
    0x5AB0CF
}

impl Default for AmbientColors {
    fn default() -> Self {
        Self {
            primary_rgb: 0x32455D,
            secondary_rgb: 0x2B3C46,
            accent_rgb: 0x5AB0CF,
        }
    }
}
