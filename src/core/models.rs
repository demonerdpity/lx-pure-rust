use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MusicSource {
    Wy,
    Tx,
    Kw,
    Kg,
    Mg,
    Soda,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
}

impl Track {
    pub fn format_duration(ms: u64) -> String {
        let total_secs = ms / 1000;
        format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
    }

    pub fn formatted_duration(&self) -> String {
        Self::format_duration(self.duration_ms)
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

/// Two darkened ambient colors (24-bit `0xRRGGBB`) derived from cover art,
/// tuned so crisp white lyrics stay high-contrast in the full-screen player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbientColors {
    pub primary_rgb: u32,
    pub secondary_rgb: u32,
}

impl Default for AmbientColors {
    fn default() -> Self {
        Self {
            primary_rgb: 0x162238,
            secondary_rgb: 0x0D111C,
        }
    }
}
